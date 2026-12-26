use io::ErrorKind;
use std::io;

use crate::{Error, Result, decoder::Bits};
use rayon::{ThreadPool, prelude::*};

pub const BLOCK_MAGIC: u64 = 0x3141_5926_5359;
pub const END_MAGIC: u64 = 0x1772_4538_5090;
const MAGIC_BITS: u8 = 48;
const MAGIC_MASK: u64 = (1_u64 << MAGIC_BITS) - 1;
const WINDOW_MASK: u64 = (1_u64 << 56) - 1;
const SCAN_CHUNK: usize = 1 << 20;
const BLOCK_PREFIX: [u8; 256] = prefix_table(BLOCK_MAGIC);
const END_PREFIX: [u8; 256] = prefix_table(END_MAGIC);

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct StreamHeaderCandidate { pub byte_offset: u64, pub block_size_100k: u8 }

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BlockCandidate { pub bit_offset: u64, pub expected_crc: u32, pub randomized: bool, pub orig_ptr: u32 }

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct EndCandidate { pub bit_offset: u64, pub expected_stream_crc: u32 }

/// Candidate stream headers and bit-level block markers found in a bzip2 input.
///
/// This is an intentionally cheap structural scan, not full validation: marker bit patterns can occur in compressed payloads, so entries after the first stream header are candidates until a decoder validates the chain.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ScanResult { pub streams: Vec<StreamHeaderCandidate>, pub blocks: Vec<BlockCandidate>, pub stream_ends: Vec<EndCandidate> }

pub fn scan(data: &[u8]) -> Result<ScanResult> { if !is_stream_header(data, 0) { return Err(Error::InvalidStreamHeader); } Ok(scan_range(data, 0, data.len())) }

pub(crate) fn scan_with_pool(data: &[u8], pool: &ThreadPool, mut cancelled: impl FnMut() -> bool) -> Result<Vec<u64>> {
    if !is_stream_header(data, 0) { return Err(Error::InvalidStreamHeader); }
    let cancellation_error = || Error::Io(io::Error::new(ErrorKind::BrokenPipe, "output reader stopped reading"));
    let chunks = data.len().div_ceil(SCAN_CHUNK);
    let mut blocks = Vec::new();
    let wave = pool.current_num_threads().max(1);
    for first in (0..chunks).step_by(wave) {
        if cancelled() { return Err(cancellation_error()); }
        let end = first.saturating_add(wave).min(chunks);
        let partial: Vec<_> = pool.install(|| {
            (first..end).into_par_iter().map(|chunk| {
                let mut offsets = Vec::new();
                scan_markers::<false>(data, chunk * SCAN_CHUNK, ((chunk + 1) * SCAN_CHUNK).min(data.len()), |bit| offsets.push(bit), |_| {});
                offsets
            }).collect()
        });
        for mut chunk in partial { blocks.append(&mut chunk); }
    }
    if cancelled() { Err(cancellation_error()) } else { Ok(blocks) }
}

fn scan_range(data: &[u8], start: usize, end: usize) -> ScanResult {
    let streams = (start..end).filter(|&offset| is_stream_header(data, offset))
        .map(|offset| StreamHeaderCandidate { byte_offset: offset as u64, block_size_100k: data[offset + 3] - b'0' }).collect();
    let (mut blocks, mut stream_ends) = (Vec::new(), Vec::new());
    scan_markers::<true>(data, start, end, |bit| {
        if let Ok(block) = parse_block(data, bit) { blocks.push(block); }
    }, |bit| {
        if let Ok(end) = parse_end(data, bit) { stream_ends.push(end); }
    });
    ScanResult { streams, blocks, stream_ends }
}

fn scan_markers<const FULL: bool>(data: &[u8], start: usize, end: usize, mut on_block: impl FnMut(u64), mut on_end: impl FnMut(u64)) {
    if data.len() < 7 || start >= end { return; }
    let mut window = (start..start + 7).fold(0_u64, |word, offset| (word << 8) | u64::from(byte_at(data, offset)));
    for byte_offset in start..end {
        let prefix = (window >> 48) as usize;
        let mut shifts = if FULL { BLOCK_PREFIX[prefix] | END_PREFIX[prefix] } else { BLOCK_PREFIX[prefix] };
        while shifts != 0 {
            let shift = shifts.trailing_zeros();
            shifts &= shifts - 1;
            let marker = (window >> (8 - shift)) & MAGIC_MASK;
            let bit_offset = byte_offset as u64 * 8 + u64::from(shift);
            if marker == BLOCK_MAGIC { on_block(bit_offset); } else if FULL && marker == END_MAGIC { on_end(bit_offset); }
        }
        window = ((window << 8) & WINDOW_MASK) | u64::from(byte_at(data, byte_offset + 7));
    }
}

const fn prefix_table(magic: u64) -> [u8; 256] {
    let mut table = [0_u8; 256];
    let mut byte = 0_usize;
    while byte < 256 {
        let mut shift = 0_u32;
        while shift < 8 {
            let wanted = (magic >> (40 + shift)) as u8;
            let kept = ((1_u16 << (8 - shift)) - 1) as u8;
            if byte as u8 & kept == wanted { table[byte] |= 1 << shift; }
            shift += 1;
        }
        byte += 1;
    }
    table
}

fn byte_at(data: &[u8], offset: usize) -> u8 { data.get(offset).copied().unwrap_or(0) }

fn is_stream_header(data: &[u8], offset: usize) -> bool { data.get(offset..offset + 3) == Some(b"BZh") && matches!(data.get(offset + 3), Some(b'1'..=b'9')) }

fn parse_block(data: &[u8], bit_offset: u64) -> Result<BlockCandidate> {
    let mut bits = Bits::at(data, bit_offset + u64::from(MAGIC_BITS))?;
    Ok(BlockCandidate { bit_offset, expected_crc: bits.read(32)?, randomized: bits.bit()?, orig_ptr: bits.read(24)? })
}

fn parse_end(data: &[u8], bit_offset: u64) -> Result<EndCandidate> {
    Ok(EndCandidate { bit_offset, expected_stream_crc: Bits::at(data, bit_offset + u64::from(MAGIC_BITS))?.read(32)? })
}
