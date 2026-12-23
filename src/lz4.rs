//! LZ4 frame and block compression/decompression implemented in safe Rust.

use std::io;
use std::io::ErrorKind;
use std::{hash::Hasher, io::Write, ops::RangeInclusive};

use rayon::{ThreadPool, ThreadPoolBuilder};
use twox_hash::XxHash32;

use crate::cursor::Cursor;
use crate::history::extend_match;
use crate::pipeline::{Job, PipelineLimits, run_ordered};
use crate::{DecodeOptions, DecodeProgress, Error, OutputSink, Result, WriterSink};

pub use crate::lz4_encode::{EncodeReport, Encoder, compress, compress_to_writer};

pub(crate) const FRAME_MAGIC: u32 = 0x184d_2204;
const LEGACY_MAGIC: u32 = 0x184c_2102;
pub(crate) const SKIPPABLE_MAGIC: RangeInclusive<u32> = 0x184d_2a50..=0x184d_2a5f;
const UNCOMPRESSED_BIT: u32 = 1 << 31;
const WINDOW_SIZE: usize = 64 * 1024;
const MIN_PARALLEL_INPUT: usize = 1024 * 1024;
const AUTO_THREAD_LIMIT: usize = 4;
const MAX_BATCH_BLOCKS: usize = 64;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BlockMode { Independent, Linked }

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Frame {
    pub compressed_start: u64, pub compressed_end: u64, pub decoded_start: u64, pub decoded_len: u64, pub block_max_size: u32, pub block_mode: BlockMode,
    pub block_checksums: bool, pub content_checksum: bool, pub declared_content_size: Option<u64>, pub first_block: usize, pub block_count: usize
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Block { pub frame: u32, pub compressed_start: u64, pub compressed_end: u64, pub decoded_start: u64, pub decoded_len: u64, pub stored: bool }

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Report { pub source_len: u64, pub decoded_len: u64, pub frames: Vec<Frame>, pub blocks: Vec<Block> }

#[derive(Debug)]
struct BlockLayout { data_start: usize, data_end: usize, stored: bool, expected_checksum: Option<u32> }

#[derive(Clone, Debug)]
struct FrameHeader { max_block_size: usize, mode: BlockMode, block_checksums: bool, content_checksum: bool, content_size: Option<u64> }

fn invalid(message: impl Into<String>) -> Error { Error::InvalidLz4(message.into()) }

fn check_output(output: &impl OutputSink) -> Result<()> {
    if output.is_cancelled() { Err(Error::Io(io::Error::new(ErrorKind::BrokenPipe, "output reader stopped reading"))) } else { Ok(()) }
}

fn worker_threads(options: DecodeOptions) -> usize {
    let requested = options.resolved_threads();
    if options.threads == 0 { requested.min(AUTO_THREAD_LIMIT) } else { requested }
}

fn read_u32(input: &mut Cursor<'_>, context: &str) -> Result<u32> {
    input.u32().ok_or_else(|| invalid(format!("truncated {context} at byte {}", input.position)))
}

fn xxhash32(data: &[u8]) -> u32 {
    let mut hasher = XxHash32::with_seed(0);
    hasher.write(data);
    hasher.finish() as u32
}

/// Read the descriptor after a frame's magic.
fn parse_frame_header(input: &mut Cursor<'_>) -> Result<FrameHeader> {
    let start = input.position;
    let [flg, bd] = input.array().ok_or_else(|| invalid("truncated frame descriptor"))?;
    if flg & 0xc0 != 0x40 { return Err(invalid(format!("unsupported frame version bits {:02x}", flg & 0xc0))); }
    if flg & 0x02 != 0 || bd & 0x8f != 0 { return Err(invalid("reserved frame descriptor bits are set")); }
    let mode = if flg & 0x20 != 0 { BlockMode::Independent } else { BlockMode::Linked };
    let max_block_size = match (bd >> 4) & 0x07 {
        4 => 64 * 1024, 5 => 256 * 1024, 6 => 1024 * 1024, 7 => 4 * 1024 * 1024,
        value => return Err(invalid(format!("unsupported block maximum-size code {value}")))
    };
    let content_size = if flg & 0x08 != 0 { Some(input.u64().ok_or_else(|| invalid("truncated frame content size"))?) } else { None };
    if flg & 0x01 != 0 {
        let dictionary = read_u32(input, "dictionary ID")?;
        return Err(invalid(format!("external dictionary {dictionary:08x} is not supported")));
    }
    let checksum = (xxhash32(&input.data[start..input.position]) >> 8) as u8;
    let [expected] = input.array().ok_or_else(|| invalid("truncated frame header checksum"))?;
    if checksum != expected { return Err(invalid(format!("header checksum mismatch: expected {expected:02x}, decoded {checksum:02x}"))); }
    Ok(FrameHeader { max_block_size, mode, block_checksums: flg & 0x10 != 0, content_checksum: flg & 0x04 != 0, content_size })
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

fn read_length(input: &[u8], position: &mut usize, initial: usize) -> Result<usize> {
    if initial != 15 { return Ok(initial); }
    let mut length = initial;
    loop {
        let extra = *input.get(*position).ok_or_else(|| invalid("truncated extended sequence length"))? as usize;
        *position += 1;
        length = length.checked_add(extra).ok_or_else(|| invalid("sequence length overflows usize"))?;
        if extra != 255 { return Ok(length); }
    }
}

fn copy_match(output: &mut Vec<u8>, dictionary: &[u8], offset: usize, mut length: usize) -> Result<()> {
    if offset == 0 || offset > dictionary.len() + output.len() {
        return Err(invalid(format!("match offset {offset} exceeds the available {}-byte history", dictionary.len() + output.len())));
    }
    let dictionary_needed = offset.saturating_sub(output.len());
    if dictionary_needed != 0 {
        let start = dictionary.len().checked_sub(dictionary_needed).ok_or_else(|| invalid("match offset exceeds the external dictionary"))?;
        let take = length.min(dictionary_needed);
        output.extend_from_slice(&dictionary[start..start + take]);
        length -= take;
    }
    if length != 0 { extend_match(output, offset, length); }
    Ok(())
}

/// Decode one raw LZ4 block using an optional preceding history dictionary.
pub fn decompress_block(input: &[u8], dictionary: &[u8], max_output: usize) -> Result<Vec<u8>> {
    let mut output = Vec::with_capacity(max_output);
    let mut position = 0;
    while position < input.len() {
        let token = input[position];
        position += 1;
        let literal_len = read_length(input, &mut position, (token >> 4) as usize)?;
        let literal_end = position.checked_add(literal_len).filter(|&end| end <= input.len()).ok_or_else(|| invalid("literal run exceeds the block"))?;
        if output.len().checked_add(literal_len).is_none_or(|length| length > max_output) {
            return Err(invalid(format!("decoded block exceeds its {max_output}-byte maximum")));
        }
        output.extend_from_slice(&input[position..literal_end]);
        position = literal_end;
        if position == input.len() { break; }
        let offset_bytes = input.get(position..position.saturating_add(2)).ok_or_else(|| invalid("truncated match offset"))?;
        position += 2;
        let offset = u16::from_le_bytes(offset_bytes.try_into().unwrap()) as usize;
        let match_len = read_length(input, &mut position, (token & 0x0f) as usize)?.checked_add(4).ok_or_else(|| invalid("match length overflows usize"))?;
        if output.len().checked_add(match_len).is_none_or(|length| length > max_output) {
            return Err(invalid(format!("decoded block exceeds its {max_output}-byte maximum")));
        }
        copy_match(&mut output, dictionary, offset, match_len)?;
    }
    Ok(output)
}

enum DecodedBlock { Stored { start: usize, end: usize }, Decoded(Vec<u8>) }

impl DecodedBlock {
    fn bytes<'a>(&'a self, source: &'a [u8]) -> &'a [u8] { match self { Self::Stored { start, end } => &source[*start..*end], Self::Decoded(bytes) => bytes } }

    fn retained_bytes(&self) -> usize { match self { Self::Stored { .. } => 0, Self::Decoded(bytes) => bytes.capacity() } }
}

fn decode_layout_block(data: &[u8], block: &BlockLayout, dictionary: &[u8], max_block_size: usize) -> Result<DecodedBlock> {
    let encoded = &data[block.data_start..block.data_end];
    if let Some(expected) = block.expected_checksum {
        let actual = xxhash32(encoded);
        if actual != expected {
            return Err(invalid(format!("block checksum mismatch at byte {}: expected {expected:08x}, decoded {actual:08x}", block.data_start)));
        }
    }
    if block.stored { Ok(DecodedBlock::Stored { start: block.data_start, end: block.data_end }) }
    else { Ok(DecodedBlock::Decoded(decompress_block(encoded, dictionary, max_block_size)?)) }
}

struct FrameCommitter<'a, S, P> {
    data: &'a [u8], output: &'a mut S, progress: &'a mut P, hasher: Option<XxHash32>, decoded_base: u64, decoded: u64, frame_number: u32,
    blocks: &'a mut Vec<Block>
}

impl<S: OutputSink, P: FnMut(DecodeProgress)> FrameCommitter<'_, S, P> {
    fn commit(&mut self, layout: &BlockLayout, decoded: DecodedBlock) -> Result<()> {
        let bytes = decoded.bytes(self.data);
        if let Some(hasher) = &mut self.hasher { hasher.write(bytes); }
        let decoded_len = bytes.len() as u64;
        match decoded {
            DecodedBlock::Stored { start, end } => self.output.write_borrowed(&self.data[start..end])?,
            DecodedBlock::Decoded(bytes) => self.output.write_owned_from(bytes, 0)?,
        }
        self.blocks.push(Block { frame: self.frame_number, compressed_start: layout.data_start as u64, compressed_end: layout.data_end as u64,
            decoded_start: self.decoded_base + self.decoded, decoded_len, stored: layout.stored });
        self.decoded = self.decoded.checked_add(decoded_len).ok_or_else(|| invalid("decoded length overflows u64"))?;
        (self.progress)(DecodeProgress { compressed_bytes: layout.data_end as u64, decoded_bytes: self.decoded_base + self.decoded });
        Ok(())
    }
}

fn decode_frame<S: OutputSink, P: FnMut(DecodeProgress)>(
    input: &mut Cursor<'_>, frame: &FrameHeader, options: DecodeOptions, pool: &mut Option<ThreadPool>, committer: &mut FrameCommitter<'_, S, P>
) -> Result<()> {
    let data = input.data;
    let threads = if frame.mode == BlockMode::Linked { 1 } else { worker_threads(options) };
    if threads == 1 {
        let mut history = if frame.mode == BlockMode::Linked { Vec::with_capacity(WINDOW_SIZE) } else { Vec::new() };
        loop {
            check_output(committer.output)?;
            let Some(block) = next_block(input, frame)? else { return Ok(()) };
            let decoded = decode_layout_block(data, &block, &history, frame.max_block_size)?;
            if frame.mode == BlockMode::Linked { update_history(&mut history, decoded.bytes(data)); }
            committer.commit(&block, decoded)?;
        }
    }

    let mut ended = false;
    while !ended {
        check_output(committer.output)?;
        let mut jobs = Vec::new();
        let mut estimated_work = 0_usize;
        let mut parse_error = None;
        while jobs.len() < MAX_BATCH_BLOCKS && (jobs.len() < threads || estimated_work < MIN_PARALLEL_INPUT) {
            match next_block(input, frame) {
                Ok(Some(block)) => {
                    let reservation = if block.stored { 0 } else { frame.max_block_size };
                    estimated_work += if block.stored && block.expected_checksum.is_some() { block.data_end - block.data_start } else { reservation };
                    jobs.push(Job { key: jobs.len(), reservation, payload: block });
                }
                Ok(None) => { ended = true; break; }
                Err(error) => {
                    parse_error = Some(error);
                    ended = true;
                    break;
                }
            }
        }
        if jobs.len() < 2 || estimated_work < MIN_PARALLEL_INPUT {
            for job in jobs {
                let decoded = decode_layout_block(data, &job.payload, &[], frame.max_block_size)?;
                committer.commit(&job.payload, decoded)?;
            }
        } else {
            if pool.is_none() {
                *pool = Some(
                    ThreadPoolBuilder::new().num_threads(threads).thread_name(|index| format!("fbz-lz4-{index}")).build()
                        .map_err(|error| invalid(error.to_string()))?);
            }
            let pool = pool.as_ref().unwrap();
            run_ordered(
                pool, &jobs, PipelineLimits { memory: options.memory_limit, active: threads.saturating_add(2) },
                |block| decode_layout_block(data, block, &[], frame.max_block_size), |result| result.as_ref().map_or(0, DecodedBlock::retained_bytes),
                |results| {
                    for job in &jobs { committer.commit(&job.payload, results.take(job.key)??)?; }
                    Ok(())
                })?;
        }
        if let Some(error) = parse_error { return Err(error); }
    }
    Ok(())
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

pub fn decompress(data: &[u8]) -> Result<Vec<u8>> { decompress_with_options(data, DecodeOptions::default()) }

pub fn decompress_with_options(data: &[u8], options: DecodeOptions) -> Result<Vec<u8>> {
    let mut output = Vec::new();
    decompress_to_writer_with_options(data, &mut output, options)?;
    Ok(output)
}

pub fn decompress_to_writer(data: &[u8], output: &mut impl Write) -> Result<Report> {
    decompress_to_writer_with_options(data, output, DecodeOptions::default())
}

pub fn decompress_to_writer_with_options(data: &[u8], output: &mut impl Write, options: DecodeOptions) -> Result<Report> {
    decompress_to_writer_with_options_and_progress(data, output, options, |_| {})
}

pub fn decompress_to_writer_with_progress(data: &[u8], output: &mut impl Write, progress: impl FnMut(DecodeProgress)) -> Result<Report> {
    decompress_to_writer_with_options_and_progress(data, output, DecodeOptions::default(), progress)
}

pub fn decompress_to_writer_with_options_and_progress(
    data: &[u8], output: &mut impl Write, options: DecodeOptions, progress: impl FnMut(DecodeProgress)) -> Result<Report> {
    let mut output = WriterSink::new(output);
    decompress_to_sink_with_options_and_progress(data, &mut output, options, progress)
}

#[doc(hidden)]
pub fn decompress_to_sink_with_options_and_progress<S: OutputSink, P: FnMut(DecodeProgress)>(
    data: &[u8], output: &mut S, options: DecodeOptions, mut progress: P) -> Result<Report> {
    let options = options.validate()?;
    let mut frames = Vec::new();
    let mut blocks = Vec::new();
    let mut decoded_total = 0_u64;
    let mut input = Cursor { data, position: 0 };
    let mut pool = None;
    while !input.rest().is_empty() {
        check_output(output)?;
        let start = input.position;
        let magic = read_u32(&mut input, "frame magic")?;
        if SKIPPABLE_MAGIC.contains(&magic) {
            let length = read_u32(&mut input, "skippable-frame length")?;
            input.bytes(length as usize).ok_or_else(|| invalid("skippable frame exceeds the input"))?;
            continue;
        }
        if magic == LEGACY_MAGIC { return Err(invalid("legacy LZ4 frames are not supported")); }
        if magic != FRAME_MAGIC { return Err(invalid(format!("wrong magic {magic:08x} at byte {start}"))); }
        let frame_number = frames.len();
        let frame = parse_frame_header(&mut input)?;
        let first_block = blocks.len();
        let decoded_len = {
            let mut committer = FrameCommitter { data, output, progress: &mut progress, hasher: frame.content_checksum.then(|| XxHash32::with_seed(0)),
                decoded_base: decoded_total, decoded: 0, frame_number: u32::try_from(frame_number).map_err(|_| invalid("too many frames"))?, blocks: &mut blocks
            };
            decode_frame(&mut input, &frame, options, &mut pool, &mut committer)?;
            if let Some(expected) = frame.content_size && committer.decoded != expected {
                return Err(invalid(format!("content size mismatch: expected {expected}, decoded {}", committer.decoded)));
            }
            if frame.content_checksum {
                let expected = read_u32(&mut input, "content checksum")?;
                let actual = committer.hasher.take().unwrap().finish() as u32;
                if actual != expected { return Err(invalid(format!("content checksum mismatch: expected {expected:08x}, decoded {actual:08x}"))); }
            }
            committer.decoded
        };
        decoded_total = decoded_total.checked_add(decoded_len).ok_or_else(|| invalid("decoded length overflows u64"))?;
        frames.push(Frame { compressed_start: start as u64, compressed_end: input.position as u64, decoded_start: decoded_total - decoded_len, decoded_len,
            block_max_size: frame.max_block_size as u32, block_mode: frame.mode, block_checksums: frame.block_checksums,
            content_checksum: frame.content_checksum, declared_content_size: frame.content_size, first_block, block_count: blocks.len() - first_block });
        progress(DecodeProgress { compressed_bytes: input.position as u64, decoded_bytes: decoded_total });
    }
    if frames.is_empty() { return Err(invalid("input contains no LZ4 frames")); }
    output.flush()?;
    progress(DecodeProgress { compressed_bytes: data.len() as u64, decoded_bytes: decoded_total });
    Ok(Report { source_len: data.len() as u64, decoded_len: decoded_total, frames, blocks })
}
