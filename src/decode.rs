#[cfg(feature = "index")] use std::io;
use std::{io::Write, mem, thread};

use crate::{
    BLOCK_MAGIC, DecodeError, DecodeFormat, END_MAGIC, Error, MAX_DECODED_BLOCK, OutputSink, Result, WriterSink, combine_stream_crc,
    decoder::{Bits, DecodedBlock, Decoder, decode_error}, format::scan_with_pool, pipeline::{Job, PipelineLimits, run_ordered, thread_pool}
};
#[cfg(feature = "index")] use crate::{BlockIndex, Index, StreamIndex};

pub const DEFAULT_MEMORY_LIMIT: usize = 1024 * 1024 * 1024;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DecodeProgress { pub compressed_bytes: u64, pub decoded_bytes: u64 }

#[derive(Clone, Copy, Debug)]
pub struct DecodeOptions {
    /// Compression format, or automatic magic/filename detection.
    pub format: DecodeFormat,
    /// Zero selects the process's available parallelism.
    pub threads: usize,
    /// Maximum decoded bytes reserved for in-flight and completed speculative blocks.
    pub memory_limit: usize,
}

impl Default for DecodeOptions { fn default() -> Self { Self { format: DecodeFormat::Auto, threads: 0, memory_limit: DEFAULT_MEMORY_LIMIT } } }

impl DecodeOptions {
    pub fn resolved_threads(self) -> usize { if self.threads != 0 { self.threads } else { thread::available_parallelism().map(usize::from).unwrap_or(1) } }

    pub(crate) fn validate(self) -> Result<Self> {
        if self.memory_limit < MAX_DECODED_BLOCK {
            return Err(Error::InvalidConfiguration(format!("memory limit must be at least {MAX_DECODED_BLOCK} bytes")));
        }
        Ok(self)
    }
}

pub fn decompress(data: &[u8], options: DecodeOptions) -> Result<Vec<u8>> {
    let mut output = Vec::new();
    decompress_to_writer(data, &mut output, options)?;
    Ok(output)
}

/// Decode to a streaming output. A one-thread request uses the same pure-Rust block codec without the indexing/speculation overhead.
pub fn decompress_to_writer(data: &[u8], output: &mut impl Write, options: DecodeOptions) -> Result<()> {
    decompress_to_writer_with_progress(data, output, options, |_| {})
}

pub fn decompress_to_writer_with_progress(data: &[u8], output: &mut impl Write, options: DecodeOptions, progress: impl FnMut(DecodeProgress)) -> Result<()> {
    let mut output = WriterSink::new(output);
    decompress_to_sink_with_progress(data, &mut output, options, progress)
}

/// Decode into an output that can take ownership of completed chunks.
#[doc(hidden)]
pub fn decompress_to_sink_with_progress(data: &[u8], output: &mut impl OutputSink, options: DecodeOptions, progress: impl FnMut(DecodeProgress)) -> Result<()> {
    decode(data, output, options, progress).map(drop)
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
    let (decoded_len, streams, blocks) = decode(data, &mut WriterSink::new(output), options, progress)?;
    Ok(Index::new(data, decoded_len, streams, blocks))
}

#[cfg(feature = "index")] type Decoded = (u64, Vec<StreamIndex>, Vec<BlockIndex>);
#[cfg(not(feature = "index"))] type Decoded = ();

/// The first block follows the 32-bit header.
const FIRST_BLOCK: u64 = 32;

fn decode(data: &[u8], output: &mut impl OutputSink, options: DecodeOptions, progress: impl FnMut(DecodeProgress)) -> Result<Decoded> {
    let options = options.validate()?;
    let threads = options.resolved_threads();
    if threads == 1 {
        let mut decoder = Decoder::default();
        return assemble(data, output, progress, |start, level| decoder.block(data, start, level));
    }

    // Emit the first block without waiting for a scan of the whole input.
    let mut first = None;
    if Bits::at(data, FIRST_BLOCK).and_then(|mut bits| bits.magic()).is_ok_and(|magic| magic == BLOCK_MAGIC) {
        let mut block = Decoder::default().block(data, FIRST_BLOCK, parse_header(data, 0)?)?;
        output.write_owned_from(mem::take(&mut block.output), 0)?;
        first = Some(block);
    }

    // The scan can also match compressed data that only looks like a marker. `assemble` follows the real blocks and skips the rest.
    let pool = thread_pool(threads, "fbz")?;
    let candidates = scan_with_pool(data, &pool, || output.is_cancelled())?.blocks;
    if candidates.len() > data.len() / 16 + 64 { return Err(Error::InvalidConfiguration("input contains too many speculative markers".into())); }
    let jobs: Vec<_> = candidates.iter().enumerate().filter(|(_, block)| first.is_none() || block.bit_offset != FIRST_BLOCK)
        .map(|(key, block)| Job { key, reservation: MAX_DECODED_BLOCK, payload: block.bit_offset }).collect();
    run_ordered(
        &pool, &jobs, PipelineLimits { memory: options.memory_limit, active: usize::MAX }, |decoder: &mut Decoder, &start| decoder.block(data, start, 9),
        |block| block.as_ref().map_or(0, |block| block.output.len()), |results| {
            assemble(data, output, progress, |start, _| {
                if start == FIRST_BLOCK && let Some(first) = first.take() { return Ok(first); }
                let key = candidates.binary_search_by_key(&start, |block| block.bit_offset).map_err(|_| decode_error(start, DecodeError::Truncated))?;
                results.discard_before(key);
                results.take(key)?
            })
        })
}

/// Follow the exact chain of streams and blocks, writing each block that `decode_block` returns for a start bit and level.
fn assemble(
    data: &[u8], output: &mut impl OutputSink, mut progress: impl FnMut(DecodeProgress), mut decode_block: impl FnMut(u64, u8) -> Result<DecodedBlock>
) -> Result<Decoded> {
    #[cfg(feature = "index")] let (mut streams, mut blocks) = (Vec::new(), Vec::new());
    let mut decoded_len = 0;
    let mut header = 0;
    while header < data.len() {
        let level = parse_header(data, header)?;
        let mut bits = Bits::at(data, header as u64 * 8 + 32)?;
        #[cfg(feature = "index")] let (first_block, decoded_start) = (blocks.len() as u64, decoded_len);
        let mut stream_crc = 0;
        let eos_bit = loop {
            let start = bits.position();
            match bits.magic()? { BLOCK_MAGIC => (), END_MAGIC => break start, _ => return Err(decode_error(start, DecodeError::InvalidMagic)) }
            let block = decode_block(start, level)?;
            if block.encoded_len > usize::from(level) * 100_000 { return Err(decode_error(start, DecodeError::BlockOverflow)); }
            output.write_owned_from(block.output, 0)?;
            #[cfg(feature = "index")]
            blocks.push(BlockIndex { compressed_start_bit: start, compressed_end_bit: block.end_bit, decoded_start: decoded_len, decoded_len: block.decoded_len,
                expected_crc: block.crc, stream: streams.len() as u64 });
            decoded_len += block.decoded_len;
            progress(DecodeProgress { compressed_bytes: block.end_bit.div_ceil(8), decoded_bytes: decoded_len });
            stream_crc = combine_stream_crc(stream_crc, block.crc);
            bits = Bits::at(data, block.end_bit)?;
        };
        if bits.read(32)? != stream_crc { return Err(decode_error(eos_bit, DecodeError::CrcMismatch)); }
        #[cfg(feature = "index")]
        streams.push(StreamIndex { compressed_header_byte: header as u64, block_size_100k: level, first_block, block_count: blocks.len() as u64 - first_block,
            decoded_start, decoded_len: decoded_len - decoded_start, eos_bit, expected_stream_crc: stream_crc });
        header = bits.position().div_ceil(8) as usize;
    }
    output.flush()?;
    progress(DecodeProgress { compressed_bytes: data.len() as u64, decoded_bytes: decoded_len });
    #[cfg(feature = "index")]
    return Ok((decoded_len, streams, blocks));
    #[cfg(not(feature = "index"))]
    Ok(())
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
