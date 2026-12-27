use io::ErrorKind;
use std::io;

use crate::{Error, Result};
use rayon::{ThreadPool, prelude::*};

pub(crate) const BLOCK_MAGIC: u64 = 0x3141_5926_5359;
pub(crate) const END_MAGIC: u64 = 0x1772_4538_5090;
const MAGIC_BITS: u8 = 48;
const MAGIC_MASK: u64 = (1_u64 << MAGIC_BITS) - 1;
const WINDOW_MASK: u64 = (1_u64 << 56) - 1;
const SCAN_CHUNK: usize = 1 << 20;
const BLOCK_PREFIX: [u8; 256] = prefix_table(BLOCK_MAGIC);

pub(crate) fn scan_with_pool(data: &[u8], pool: &ThreadPool, mut cancelled: impl FnMut() -> bool) -> Result<Vec<u64>> {
    let cancellation_error = || Error::Io(io::Error::new(ErrorKind::BrokenPipe, "output reader stopped reading"));
    let chunks = data.len().div_ceil(SCAN_CHUNK);
    let mut blocks = Vec::new();
    let wave = pool.current_num_threads().max(1);
    for first in (0..chunks).step_by(wave) {
        if cancelled() { return Err(cancellation_error()); }
        let end = first.saturating_add(wave).min(chunks);
        let partial: Vec<_> = pool.install(|| {
            (first..end).into_par_iter().map(|chunk| scan_block_markers(data, chunk * SCAN_CHUNK, ((chunk + 1) * SCAN_CHUNK).min(data.len()))).collect()
        });
        for mut chunk in partial { blocks.append(&mut chunk); }
    }
    if cancelled() { Err(cancellation_error()) } else { Ok(blocks) }
}

fn scan_block_markers(data: &[u8], start: usize, end: usize) -> Vec<u64> {
    let mut offsets = Vec::new();
    if data.len() < 7 || start >= end { return offsets; }
    let mut window = (start..start + 7).fold(0_u64, |word, offset| (word << 8) | u64::from(byte_at(data, offset)));
    for byte_offset in start..end {
        let mut shifts = BLOCK_PREFIX[(window >> 48) as usize];
        while shifts != 0 {
            let shift = shifts.trailing_zeros();
            shifts &= shifts - 1;
            if (window >> (8 - shift)) & MAGIC_MASK == BLOCK_MAGIC { offsets.push(byte_offset as u64 * 8 + u64::from(shift)); }
        }
        window = ((window << 8) & WINDOW_MASK) | u64::from(byte_at(data, byte_offset + 7));
    }
    offsets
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
