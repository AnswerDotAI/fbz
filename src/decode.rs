#[cfg(feature = "index")] use std::io;
use std::{io::Write, mem};

#[cfg(feature = "serde")] use serde::Serialize;

#[cfg(feature = "index")] use crate::Index;
use crate::{
    DecodeError, DecodeOptions, DecodeProgress, MAX_DECODED_BLOCK, OutputSink, Result, WriterSink, combine_stream_crc,
    decoder::{Bits, DecodedBlock, Decoder, decode_error}, format::{BLOCK_MAGIC, END_MAGIC, scan_with_pool},
    pipeline::{Job, PipelineLimits, Workers, run_ordered, thread_pool}
};

#[derive(Clone, Debug, PartialEq, Eq)]
#[cfg_attr(feature = "serde", derive(Serialize))]
pub struct BlockIndex {
    pub compressed_start_bit: u64, pub compressed_end_bit: u64, pub decoded_start: u64,
    #[cfg_attr(feature = "serde", serde(rename = "decoded_bytes"))] pub decoded_len: u64, pub expected_crc: u32, pub stream: u64
}

#[derive(Clone, Debug, PartialEq, Eq)]
#[cfg_attr(feature = "serde", derive(Serialize))]
pub struct StreamIndex {
    #[cfg_attr(feature = "serde", serde(rename = "header_byte"))] pub compressed_header_byte: u64, pub block_size_100k: u8, pub first_block: u64,
    pub block_count: u64, pub decoded_start: u64, #[cfg_attr(feature = "serde", serde(rename = "decoded_bytes"))] pub decoded_len: u64, pub eos_bit: u64,
    #[cfg_attr(feature = "serde", serde(rename = "expected_crc"))] pub expected_stream_crc: u32
}

/// Validated stream and block layout of a decoded bzip2 input.
#[derive(Clone, Debug, PartialEq, Eq)]
#[cfg_attr(feature = "serde", derive(Serialize))]
pub struct Bzip2Report {
    #[cfg_attr(feature = "serde", serde(rename = "source_bytes"))] pub source_len: u64,
    #[cfg_attr(feature = "serde", serde(rename = "decoded_bytes"))] pub decoded_len: u64, pub streams: Vec<StreamIndex>, pub blocks: Vec<BlockIndex>
}

/// Decode into an output that can take ownership of completed chunks.
pub(crate) fn decompress_to_sink_with_progress(
    data: &[u8], output: &mut impl OutputSink, options: DecodeOptions, progress: impl FnMut(DecodeProgress)) -> Result<()> {
    decode(data, output, options, progress).map(drop)
}

/// Decode a complete bzip2 input, return its validated stream/block layout, and report completed work.
pub fn decode_bzip2_to_writer_with_progress(
    data: &[u8], output: &mut impl Write, options: DecodeOptions, progress: impl FnMut(DecodeProgress)) -> Result<Bzip2Report> {
    decode(data, &mut WriterSink::new(output), options, progress)
}

#[cfg(feature = "index")]
pub fn build_index(data: &[u8], options: DecodeOptions) -> Result<Index> { build_index_with_progress(data, options, |_| {}) }

#[cfg(feature = "index")]
pub fn build_index_with_progress(data: &[u8], options: DecodeOptions, progress: impl FnMut(DecodeProgress)) -> Result<Index> {
    decode_to_writer_with_progress(data, &mut io::sink(), options, progress)
}

/// Decode a complete bzip2 input, validate every CRC, and build its block index.
#[cfg(feature = "index")]
pub fn decode_to_writer(data: &[u8], output: &mut impl Write, options: DecodeOptions) -> Result<Index> {
    decode_to_writer_with_progress(data, output, options, |_| {})
}

/// Decode a complete bzip2 input, return its index, and report completed work.
#[cfg(feature = "index")]
pub fn decode_to_writer_with_progress(data: &[u8], output: &mut impl Write, options: DecodeOptions, progress: impl FnMut(DecodeProgress)) -> Result<Index> {
    let report = decode_bzip2_to_writer_with_progress(data, output, options, progress)?;
    Ok(Index::from_report(data, report))
}

struct ActiveStream { header: usize, level: u8, bit: u64, first_block: u64, decoded_start: u64, stream_crc: u32 }

struct Assembler<'a, O, P> {
    data: &'a [u8], output: &'a mut O, progress: P, streams: Vec<StreamIndex>, blocks: Vec<BlockIndex>, next_header: usize, stream: Option<ActiveStream>,
    decoded_len: u64
}

impl<'a, O: OutputSink, P: FnMut(DecodeProgress)> Assembler<'a, O, P> {
    /// Follow the exact stream/block chain until EOF (`Ok(None)`) or until `decode_block` pauses at a `BLOCK_MAGIC` bit offset.
    fn run(&mut self, mut decode_block: impl FnMut(u64, u8) -> Result<Option<DecodedBlock>>) -> Result<Option<u64>> {
        loop {
            let s = match &mut self.stream {
                Some(s) => s,
                None => {
                    if self.next_header >= self.data.len() { return Ok(None); }
                    let level = parse_header(self.data, self.next_header)?;
                    let first_block = self.blocks.len() as u64;
                    self.stream.insert(ActiveStream { header: self.next_header, level, bit: self.next_header as u64 * 8 + 32, first_block,
                        decoded_start: self.decoded_len, stream_crc: 0 })
                }
            };
            let mut bits = Bits::at(self.data, s.bit)?;
            let start = s.bit;
            match bits.magic()? {
                BLOCK_MAGIC => {
                    let Some(block) = decode_block(start, s.level)? else { return Ok(Some(start)); };
                    if block.encoded_len > usize::from(s.level) * 100_000 { return Err(decode_error(start, DecodeError::BlockOverflow)); }
                    let block_len = block.output.len() as u64;
                    self.output.write_owned_from(block.output, 0)?;
                    self.blocks.push(BlockIndex { compressed_start_bit: start, compressed_end_bit: block.end_bit, decoded_start: self.decoded_len,
                        decoded_len: block_len, expected_crc: block.crc, stream: self.streams.len() as u64 });
                    self.decoded_len += block_len;
                    (self.progress)(DecodeProgress { compressed_bytes: block.end_bit.div_ceil(8), decoded_bytes: self.decoded_len });
                    s.stream_crc = combine_stream_crc(s.stream_crc, block.crc);
                    s.bit = block.end_bit;
                }
                END_MAGIC => {
                    if bits.read(32)? != s.stream_crc { return Err(decode_error(start, DecodeError::CrcMismatch)); }
                    self.streams.push(StreamIndex { compressed_header_byte: s.header as u64, block_size_100k: s.level, first_block: s.first_block,
                        block_count: self.blocks.len() as u64 - s.first_block, decoded_start: s.decoded_start, decoded_len: self.decoded_len - s.decoded_start,
                        eos_bit: start, expected_stream_crc: s.stream_crc });
                    self.next_header = bits.position().div_ceil(8) as usize;
                    self.stream = None;
                }
                _ => return Err(decode_error(start, DecodeError::InvalidMagic)),
            }
        }
    }
}

fn decode(data: &[u8], output: &mut impl OutputSink, options: DecodeOptions, progress: impl FnMut(DecodeProgress)) -> Result<Bzip2Report> {
    let options = options.validate()?;
    if data.is_empty() { return Err(decode_error(0, DecodeError::Truncated)); }
    let threads = options.resolved_threads();
    let mut assembler = Assembler { data, output, progress, streams: Vec::new(), blocks: Vec::new(), next_header: 0, stream: None, decoded_len: 0 };
    let mut serial = Decoder::default();
    let mut emitted = false;
    // Emit the first block immediately; pause at the second block when parallel to scan the remainder.
    let paused = assembler.run(|start, level| {
        if threads > 1 && mem::replace(&mut emitted, true) { return Ok(None); }
        Ok(Some(serial.block(data, start, level)?))
    })?;
    if let Some(resume_bit) = paused {
        let pool = thread_pool(threads, "fbz")?;
        let start_byte = (resume_bit / 8) as usize;
        let mut candidates = scan_with_pool(data, start_byte, &pool, || assembler.output.is_cancelled())?;
        candidates.retain(|&bit| bit >= resume_bit);
        if candidates.len() > (data.len() - start_byte) / 16 + 64 { assembler.run(|start, level| Ok(Some(serial.block(data, start, level)?)))?; } else {
            let jobs: Vec<_> = candidates.iter().enumerate().map(|(key, &bit)| Job { key, reservation: MAX_DECODED_BLOCK, payload: bit }).collect();
            run_ordered(
                Workers::Pool(&pool), &jobs, PipelineLimits { memory: options.memory_limit, active: usize::MAX },
                |decoder: &mut Decoder, &start| decoder.block(data, start, 9), |block| block.as_ref().map_or(0, |block| block.output.len()), |results| {
                    assembler.run(|start, _| {
                        let key = candidates.binary_search(&start).map_err(|_| decode_error(start, DecodeError::Truncated))?;
                        results.discard_before(key);
                        Ok(Some(results.take(key)??))
                    })
                })?;
        }
    }
    assembler.output.flush()?;
    (assembler.progress)(DecodeProgress { compressed_bytes: data.len() as u64, decoded_bytes: assembler.decoded_len });
    Ok(Bzip2Report { source_len: data.len() as u64, decoded_len: assembler.decoded_len, streams: assembler.streams, blocks: assembler.blocks })
}

/// Read the stream header at a byte offset and return its level.
fn parse_header(data: &[u8], offset: usize) -> Result<u8> {
    let bit = offset as u64 * 8;
    match data.get(offset..offset + 4) {
        Some([b'B', b'Z', b'h', level @ b'1'..=b'9']) => Ok(level - b'0'),
        Some([b'B', b'Z', b'h', _]) => Err(decode_error(bit + 24, DecodeError::InvalidLevel)), Some(_) => Err(decode_error(bit, DecodeError::InvalidMagic)),
        None => Err(decode_error(bit, DecodeError::Truncated))
    }
}
