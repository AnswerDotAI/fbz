//! LZ4 frame and block compression/decompression implemented in safe Rust.

use std::{borrow::Cow, hash::Hasher, io::Write, ops::RangeInclusive};

use rayon::{ThreadPool, prelude::*};
#[cfg(feature = "serde")] use serde::{Serialize, Serializer};
use twox_hash::XxHash32;

use crate::{
    DecodeOptions, DecodeProgress, Error, OutputSink, Result, WriterSink, cursor::Cursor, history::extend_match, output::check_cancelled, pipeline::thread_pool,
};

pub use crate::lz4_encode::{EncodeReport, Encoder};

pub(crate) const FRAME_MAGIC: u32 = 0x184d_2204;
const LEGACY_MAGIC: u32 = 0x184c_2102;
pub(crate) const SKIPPABLE_MAGIC: RangeInclusive<u32> = 0x184d_2a50..=0x184d_2a5f;
pub(crate) const UNCOMPRESSED_BIT: u32 = 1 << 31;
pub(crate) const FLG_VERSION: u8 = 0x40;
pub(crate) const FLG_BLOCK_INDEPENDENT: u8 = 0x20;
pub(crate) const FLG_CONTENT_CHECKSUM: u8 = 0x04;
pub(crate) const BLOCK_MAX_SIZES: [(u8, usize); 4] = [(4, 64 * 1024), (5, 256 * 1024), (6, 1024 * 1024), (7, 4 * 1024 * 1024)];
const WINDOW_SIZE: usize = 64 * 1024;
const MIN_PARALLEL_INPUT: usize = 1024 * 1024;
const AUTO_THREAD_LIMIT: usize = 4;
const MAX_BATCH_BLOCKS: usize = 64;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BlockMode { Independent, Linked }

impl BlockMode { pub fn as_str(self) -> &'static str { match self { Self::Independent => "independent", Self::Linked => "linked" } } }

#[cfg(feature = "serde")]
impl Serialize for BlockMode {
    fn serialize<S: Serializer>(&self, serializer: S) -> std::result::Result<S::Ok, S::Error> { serializer.serialize_str(self.as_str()) }
}

#[derive(Clone, Debug, PartialEq, Eq)]
#[cfg_attr(feature = "serde", derive(Serialize))]
pub struct Frame {
    pub compressed_start: u64, pub compressed_end: u64, pub decoded_start: u64,
    #[cfg_attr(feature = "serde", serde(rename = "decoded_bytes"))] pub decoded_len: u64, pub block_max_size: u32, pub block_mode: BlockMode,
    pub block_checksums: bool, pub content_checksum: bool, pub declared_content_size: Option<u64>, pub first_block: usize, pub block_count: usize
}

#[derive(Clone, Debug, PartialEq, Eq)]
#[cfg_attr(feature = "serde", derive(Serialize))]
pub struct Block {
    pub frame: u32, pub compressed_start: u64, pub compressed_end: u64, pub decoded_start: u64,
    #[cfg_attr(feature = "serde", serde(rename = "decoded_bytes"))] pub decoded_len: u64, pub stored: bool
}

#[derive(Clone, Debug, PartialEq, Eq)]
#[cfg_attr(feature = "serde", derive(Serialize))]
pub struct Report {
    #[cfg_attr(feature = "serde", serde(rename = "source_bytes"))] pub source_len: u64,
    #[cfg_attr(feature = "serde", serde(rename = "decoded_bytes"))] pub decoded_len: u64, pub frames: Vec<Frame>, pub blocks: Vec<Block>
}

#[derive(Debug)]
struct BlockLayout { data_start: usize, data_end: usize, stored: bool, expected_checksum: Option<u32> }

#[derive(Clone, Debug)]
struct FrameHeader { max_block_size: usize, mode: BlockMode, block_checksums: bool, content_checksum: bool, content_size: Option<u64> }

fn invalid(message: impl Into<String>) -> Error { Error::InvalidLz4(message.into()) }

fn read_u32(input: &mut Cursor<'_>, context: &str) -> Result<u32> {
    input.u32().ok_or_else(|| invalid(format!("truncated {context} at byte {}", input.position)))
}

pub(crate) fn xxhash32(data: &[u8]) -> u32 {
    let mut hasher = XxHash32::with_seed(0);
    hasher.write(data);
    hasher.finish() as u32
}

/// Read the descriptor after a frame's magic.
fn parse_frame_header(input: &mut Cursor<'_>) -> Result<FrameHeader> {
    let start = input.position;
    let [flg, bd] = input.array().ok_or_else(|| invalid("truncated frame descriptor"))?;
    if flg & 0xc0 != FLG_VERSION { return Err(invalid(format!("unsupported frame version bits {:02x}", flg & 0xc0))); }
    if flg & 0x02 != 0 || bd & 0x8f != 0 { return Err(invalid("reserved frame descriptor bits are set")); }
    let mode = if flg & FLG_BLOCK_INDEPENDENT != 0 { BlockMode::Independent } else { BlockMode::Linked };
    let size_code = (bd >> 4) & 0x07;
    let max_block_size = BLOCK_MAX_SIZES.iter().find_map(|&(code, size)| (code == size_code).then_some(size))
        .ok_or_else(|| invalid(format!("unsupported block maximum-size code {size_code}")))?;
    let content_size = if flg & 0x08 != 0 { Some(input.u64().ok_or_else(|| invalid("truncated frame content size"))?) } else { None };
    if flg & 0x01 != 0 {
        let dictionary = read_u32(input, "dictionary ID")?;
        return Err(invalid(format!("external dictionary {dictionary:08x} is not supported")));
    }
    let checksum = (xxhash32(&input.data[start..input.position]) >> 8) as u8;
    let expected = input.u8().ok_or_else(|| invalid("truncated frame header checksum"))?;
    if checksum != expected { return Err(invalid(format!("header checksum mismatch: expected {expected:02x}, decoded {checksum:02x}"))); }
    Ok(FrameHeader { max_block_size, mode, block_checksums: flg & 0x10 != 0, content_checksum: flg & FLG_CONTENT_CHECKSUM != 0, content_size })
}

fn next_block(input: &mut Cursor<'_>, frame: &FrameHeader) -> Result<Option<BlockLayout>> {
    let start = input.position;
    let value = read_u32(input, "block header")?;
    if value == 0 { return Ok(None); }
    let stored = value & UNCOMPRESSED_BIT != 0;
    let size = (value & !UNCOMPRESSED_BIT) as usize;
    if size == 0 || size > frame.max_block_size {
        return Err(invalid(format!("block at byte {start} has invalid size {size} for {}-byte frames", frame.max_block_size)));
    }
    let data_start = input.position;
    input.bytes(size).ok_or_else(|| invalid("block data exceeds the frame"))?;
    let data_end = input.position;
    let expected_checksum = frame.block_checksums.then(|| read_u32(input, "block checksum")).transpose()?;
    Ok(Some(BlockLayout { data_start, data_end, stored, expected_checksum }))
}

fn read_length(input: &mut Cursor<'_>, initial: u8) -> Result<usize> {
    let mut length = usize::from(initial);
    if initial != 15 { return Ok(length); }
    loop {
        let extra = input.u8().ok_or_else(|| invalid("truncated extended sequence length"))?;
        length += usize::from(extra);
        if extra != 255 { return Ok(length); }
    }
}

fn copy_match(output: &mut Vec<u8>, dictionary: &[u8], offset: usize, mut length: usize) -> Result<()> {
    let history = dictionary.len() + output.len();
    if offset == 0 || offset > history { return Err(invalid(format!("match offset {offset} exceeds the available {history}-byte history"))); }
    if offset > output.len() {
        let start = history - offset;
        let take = length.min(offset - output.len());
        output.extend_from_slice(&dictionary[start..start + take]);
        length -= take;
    }
    if length != 0 { extend_match(output, offset, length); }
    Ok(())
}

/// Decode one raw LZ4 block using an optional preceding history dictionary.
pub fn decompress_block(input: &[u8], dictionary: &[u8], max_output: usize) -> Result<Vec<u8>> {
    let mut input = Cursor { data: input, position: 0 };
    let mut output = Vec::with_capacity(max_output.min(input.data.len().saturating_mul(4).max(4096)));
    let check_room = |output: &Vec<u8>, length| {
        if length > max_output - output.len() { Err(invalid(format!("decoded block exceeds its {max_output}-byte maximum"))) } else { Ok(()) }
    };
    while let Some(token) = input.u8() {
        let literal_len = read_length(&mut input, token >> 4)?;
        let literals = input.bytes(literal_len).ok_or_else(|| invalid("literal run exceeds the block"))?;
        check_room(&output, literal_len)?;
        output.extend_from_slice(literals);
        if input.rest().is_empty() { break; }
        let offset = input.u16().ok_or_else(|| invalid("truncated match offset"))?;
        let match_len = read_length(&mut input, token & 0x0f)? + 4;
        check_room(&output, match_len)?;
        copy_match(&mut output, dictionary, offset.into(), match_len)?;
    }
    Ok(output)
}

fn decode_layout_block<'a>(data: &'a [u8], block: &BlockLayout, dictionary: &[u8], max_block_size: usize) -> Result<Cow<'a, [u8]>> {
    let encoded = &data[block.data_start..block.data_end];
    if let Some(expected) = block.expected_checksum {
        let actual = xxhash32(encoded);
        if actual != expected {
            return Err(invalid(format!("block checksum mismatch at byte {}: expected {expected:08x}, decoded {actual:08x}", block.data_start)));
        }
    }
    Ok(if block.stored { encoded.into() } else { decompress_block(encoded, dictionary, max_block_size)?.into() })
}

fn update_history(history: &mut Vec<u8>, bytes: &[u8]) {
    if bytes.len() >= WINDOW_SIZE {
        history.clear();
        history.extend_from_slice(&bytes[bytes.len() - WINDOW_SIZE..]);
        return;
    }
    let excess = history.len().saturating_add(bytes.len()).saturating_sub(WINDOW_SIZE);
    if excess != 0 { history.drain(..excess); }
    history.extend_from_slice(bytes);
}

struct Decoder<'a, S, P> {
    output: &'a mut S, progress: P, options: DecodeOptions, pool: Option<ThreadPool>, decoded: u64, frames: Vec<Frame>, blocks: Vec<Block>
}

impl<'a, S: OutputSink, P: FnMut(DecodeProgress)> Decoder<'a, S, P> {
    fn commit(&mut self, frame: u32, hasher: &mut Option<XxHash32>, layout: &BlockLayout, bytes: Cow<'_, [u8]>) -> Result<()> {
        if let Some(hasher) = hasher { hasher.write(&bytes); }
        let decoded_len = bytes.len() as u64;
        match bytes { Cow::Borrowed(bytes) => self.output.write_borrowed(bytes)?, Cow::Owned(bytes) => self.output.write_owned_from(bytes, 0)? }
        self.blocks.push(Block { frame, compressed_start: layout.data_start as u64, compressed_end: layout.data_end as u64, decoded_start: self.decoded,
            decoded_len, stored: layout.stored });
        self.decoded += decoded_len;
        (self.progress)(DecodeProgress { compressed_bytes: layout.data_end as u64, decoded_bytes: self.decoded });
        Ok(())
    }

    fn decode_frame(&mut self, input: &mut Cursor<'_>, start: usize, header: FrameHeader) -> Result<()> {
        let frame_idx = u32::try_from(self.frames.len()).map_err(|_| invalid("too many LZ4 frames"))?;
        let first_block = self.blocks.len();
        let decoded_start = self.decoded;
        let mut hasher = header.content_checksum.then(|| XxHash32::with_seed(0));
        let linked = header.mode == BlockMode::Linked;
        let max_batch = (self.options.memory_limit / header.max_block_size).clamp(1, MAX_BATCH_BLOCKS);
        let threads = if linked { 1 } else { self.options.auto_threads(AUTO_THREAD_LIMIT).min(max_batch) };
        let batch_limit = if threads == 1 { 1 } else { max_batch };
        let (data, mut history, mut blocks, mut end) = (input.data, Vec::new(), Vec::new(), None);
        while end.is_none() {
            check_cancelled(self.output.is_cancelled())?;
            blocks.clear();
            let (mut work, mut work_blocks) = (0, 0);
            while end.is_none() && blocks.len() < batch_limit && (work_blocks < threads || work < MIN_PARALLEL_INPUT) {
                match next_block(input, &header) {
                    Ok(Some(block)) => {
                        let w = if !block.stored { header.max_block_size }
                        else if block.expected_checksum.is_some() { block.data_end - block.data_start }
                        else { 0 };
                        if w > 0 {
                            work += w;
                            work_blocks += 1;
                        }
                        blocks.push(block);
                    }
                    stop => end = Some(stop.map(drop)),
                }
            }
            if work_blocks < 2 || work < MIN_PARALLEL_INPUT {
                for block in &blocks {
                    let bytes = decode_layout_block(data, block, &history, header.max_block_size)?;
                    if linked { update_history(&mut history, &bytes); }
                    self.commit(frame_idx, &mut hasher, block, bytes)?;
                }
            } else {
                let pool = match &mut self.pool { Some(pool) => pool, None => self.pool.insert(thread_pool(threads, "fbz-lz4")?) };
                let decoded: Vec<_> = pool.install(|| blocks.par_iter().map(|block| decode_layout_block(data, block, &[], header.max_block_size)).collect());
                for (block, bytes) in blocks.iter().zip(decoded) { self.commit(frame_idx, &mut hasher, block, bytes?)?; }
            }
        }
        end.unwrap()?;
        let decoded_len = self.decoded - decoded_start;
        if let Some(expected) = header.content_size && decoded_len != expected {
            return Err(invalid(format!("content size mismatch: expected {expected}, decoded {decoded_len}")));
        }
        if let Some(hasher) = hasher {
            let expected = read_u32(input, "content checksum")?;
            let actual = hasher.finish() as u32;
            if actual != expected { return Err(invalid(format!("content checksum mismatch: expected {expected:08x}, decoded {actual:08x}"))); }
        }
        let block_count = self.blocks.len() - first_block;
        self.frames.push(Frame { compressed_start: start as u64, compressed_end: input.position as u64, decoded_start, decoded_len,
            block_max_size: header.max_block_size as u32, block_mode: header.mode, block_checksums: header.block_checksums,
            content_checksum: header.content_checksum, declared_content_size: header.content_size, first_block, block_count });
        (self.progress)(DecodeProgress { compressed_bytes: input.position as u64, decoded_bytes: self.decoded });
        Ok(())
    }
}

pub fn decompress(data: &[u8], options: DecodeOptions) -> Result<Vec<u8>> {
    let mut output = Vec::new();
    decompress_to_writer(data, &mut output, options)?;
    Ok(output)
}

pub fn decompress_to_writer(data: &[u8], output: &mut impl Write, options: DecodeOptions) -> Result<Report> {
    decompress_to_writer_with_progress(data, output, options, |_| {})
}

pub fn decompress_to_writer_with_progress(
    data: &[u8], output: &mut impl Write, options: DecodeOptions, progress: impl FnMut(DecodeProgress)) -> Result<Report> {
    decompress_to_sink_with_progress(data, &mut WriterSink::new(output), options, progress)
}

pub(crate) fn decompress_to_sink_with_progress<S: OutputSink, P: FnMut(DecodeProgress)>(
    data: &[u8], output: &mut S, options: DecodeOptions, progress: P) -> Result<Report> {
    let options = options.validate()?;
    let mut input = Cursor { data, position: 0 };
    let mut decoder = Decoder { output, progress, options, pool: None, decoded: 0, frames: Vec::new(), blocks: Vec::new() };
    while !input.rest().is_empty() {
        check_cancelled(decoder.output.is_cancelled())?;
        let start = input.position;
        let magic = read_u32(&mut input, "frame magic")?;
        if SKIPPABLE_MAGIC.contains(&magic) {
            let length = read_u32(&mut input, "skippable-frame length")?;
            input.bytes(length as usize).ok_or_else(|| invalid("skippable frame exceeds the input"))?;
            continue;
        }
        if magic == LEGACY_MAGIC { return Err(invalid("legacy LZ4 frames are not supported")); }
        if magic != FRAME_MAGIC { return Err(invalid(format!("wrong magic {magic:08x} at byte {start}"))); }
        let header = parse_frame_header(&mut input)?;
        decoder.decode_frame(&mut input, start, header)?;
    }
    if decoder.frames.is_empty() { return Err(invalid("input contains no LZ4 frames")); }
    decoder.output.flush()?;
    (decoder.progress)(DecodeProgress { compressed_bytes: data.len() as u64, decoded_bytes: decoder.decoded });
    Ok(Report { source_len: data.len() as u64, decoded_len: decoder.decoded, frames: decoder.frames, blocks: decoder.blocks })
}
