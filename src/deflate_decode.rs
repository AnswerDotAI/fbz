//! Safe Rust LSB-first raw DEFLATE decoder with speculative parallel chunking.

use crc32fast::Hasher;
#[cfg(feature = "serde")] use serde::{Serialize, Serializer};
use std::sync::OnceLock;

use crate::{
    DecodeOptions, DecodeProgress, Error, OutputSink, Result, deflate::{CODE_LENGTH_ORDER, DISTANCE_BASE, DISTANCE_EXTRA, LENGTH_BASE, LENGTH_EXTRA},
    history::extend_match, pipeline::{Job, PipelineLimits, StagedResults, run_staged_ordered}
};

const WINDOW_SIZE: usize = 32 * 1024;
pub(crate) const OUTPUT_CHUNK: usize = 64 * 1024;
const HISTORY_COMPACT: usize = 1024 * 1024;
const MAX_CODE_BITS: usize = 15;
const PARALLEL_GRID: usize = 512 * 1024;
const MIN_PARALLEL_INPUT: usize = 16 * 1024 * 1024;
const PARALLEL_OUTPUT_LIMIT: usize = 8 * 1024 * 1024;
const PARALLEL_JOB_MEMORY: usize = 2 * PARALLEL_OUTPUT_LIMIT + 64 * 1024;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BlockKind { Stored, FixedHuffman, DynamicHuffman }

impl BlockKind {
    pub fn as_str(self) -> &'static str { match self { Self::Stored => "stored", Self::FixedHuffman => "fixed", Self::DynamicHuffman => "dynamic" } }
}

#[cfg(feature = "serde")]
impl Serialize for BlockKind {
    fn serialize<S: Serializer>(&self, serializer: S) -> std::result::Result<S::Ok, S::Error> { serializer.serialize_str(self.as_str()) }
}

#[derive(Clone, Debug, PartialEq, Eq)]
#[cfg_attr(feature = "serde", derive(Serialize))]
pub struct Block {
    pub member: u32, pub kind: BlockKind, #[cfg_attr(feature = "serde", serde(rename = "final"))] pub final_block: bool, pub compressed_start_bit: u64,
    pub compressed_end_bit: u64, pub decoded_start: u64, #[cfg_attr(feature = "serde", serde(rename = "decoded_bytes"))] pub decoded_len: u64
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DeflateReport {
    pub source_len: u64, pub compressed_end_bit: u64, pub decoded_len: u64, pub crc: u32, pub blocks: Vec<Block>, pub speculative_chunks: u64,
    pub fallback_chunks: u64
}

/// Decode one raw DEFLATE stream into an output that can take ownership of completed chunks.
pub(crate) fn decompress_to_sink_with_progress(
    data: &[u8], output: &mut impl OutputSink, options: DecodeOptions, mut progress: impl FnMut(DecodeProgress)) -> Result<DeflateReport> {
    let options = options.validate()?;
    let stream = DeflateStream { start_byte: 0, end_byte: data.len(), member: 0, decoded_base: 0 };
    let report = decompress_stream(data, stream, output, options, &mut progress)?;
    if (report.compressed_end_bit as usize).div_ceil(8) != data.len() {
        return Err(invalid_bit(report.compressed_end_bit as usize, "trailing data after final DEFLATE block"));
    }
    output.flush()?;
    progress(DecodeProgress { compressed_bytes: data.len() as u64, decoded_bytes: report.decoded_len });
    Ok(report)
}

struct MarkerOutput { marked: Vec<u16>, clean: Vec<u8>, clean_start: usize, limit: usize, clean_mode: bool, over_budget: bool }

impl MarkerOutput {
    fn new(limit: usize) -> Self { Self { marked: Vec::new(), clean: Vec::new(), clean_start: 0, limit, clean_mode: false, over_budget: false } }

    fn len(&self) -> usize { self.marked.len() + self.clean.len().saturating_sub(self.clean_start) }

    fn ensure_capacity(&mut self, additional: usize) -> Result<()> {
        if additional > self.limit.saturating_sub(self.len()) {
            self.over_budget = true;
            return Err(invalid("parallel DEFLATE chunk exceeded its memory budget"));
        }
        Ok(())
    }

    fn try_clean(&mut self) {
        if self.clean_mode || self.marked.len() < WINDOW_SIZE { return; }
        let suffix = &self.marked[self.marked.len() - WINDOW_SIZE..];
        if suffix.iter().any(|&symbol| symbol > u8::MAX as u16) { return; }
        self.clean = Vec::with_capacity(WINDOW_SIZE + 4 * PARALLEL_GRID);
        self.clean.extend(suffix.iter().map(|&symbol| symbol as u8));
        self.clean_start = WINDOW_SIZE;
        self.clean_mode = true;
    }
}

impl DeflateOutput for MarkerOutput {
    fn total_decoded(&self) -> u64 { self.len() as u64 }

    fn emit(&mut self, byte: u8) -> Result<()> {
        self.ensure_capacity(1)?;
        if self.clean_mode { self.clean.push(byte); }
        else { self.marked.push(u16::from(byte)); }
        Ok(())
    }

    fn extend(&mut self, bytes: &[u8]) -> Result<()> {
        self.ensure_capacity(bytes.len())?;
        if self.clean_mode { self.clean.extend_from_slice(bytes); }
        else { self.marked.extend(bytes.iter().map(|&byte| u16::from(byte))); }
        Ok(())
    }

    fn copy(&mut self, distance: usize, length: usize) -> Result<()> {
        self.ensure_capacity(length)?;
        if self.clean_mode {
            let available = self.clean.len().min(WINDOW_SIZE);
            if distance == 0 || distance > available { return Err(invalid(format!("back-reference distance {distance} exceeds {available} available bytes"))); }
            extend_match(&mut self.clean, distance, length);
            return Ok(());
        }

        if distance == 0 || distance > WINDOW_SIZE { return Err(invalid(format!("back-reference distance {distance} exceeds {WINDOW_SIZE} available bytes"))); }
        self.marked.reserve(length);
        let append_start = self.marked.len();
        let mut copied = 0;
        if distance > append_start {
            let from_window = (distance - append_start).min(length);
            let first = WINDOW_SIZE + append_start - distance;
            self.marked.extend((0..from_window).map(|offset| (WINDOW_SIZE + first + offset) as u16));
            copied = from_window;
        }
        if copied < length { extend_match(&mut self.marked, distance, length - copied); }
        Ok(())
    }
}

struct Segment {
    start_bit: usize, end_bit: usize, marked: Vec<u16>, clean: Vec<u8>, clean_start: usize, clean_crc: Hasher, blocks: Vec<Block>, final_block: bool
}

impl Segment {
    fn clean_output(&self) -> &[u8] { &self.clean[self.clean_start..] }

    fn retained_bytes(&self) -> usize { self.marked.capacity() * size_of::<u16>() + self.clean.capacity() + self.blocks.capacity() * size_of::<Block>() }
}

enum SegmentError { Budget(Error), Invalid }

fn decode_segment(data: &[u8], start_bit: usize, stop_bit: usize, output_limit: usize) -> std::result::Result<Segment, SegmentError> {
    let mut bits = Bits::at(data, start_bit).map_err(|_| SegmentError::Invalid)?;
    let mut emitter = MarkerOutput::new(output_limit);
    let mut blocks = Vec::new();
    let final_block = loop {
        let block =
            decode_block(&mut bits, &mut emitter).map_err(|error| if emitter.over_budget { SegmentError::Budget(error) } else { SegmentError::Invalid })?;
        emitter.try_clean();
        let (final_block, stop) = (block.final_block, bits.position_bits() >= stop_bit && block.kind == BlockKind::DynamicHuffman);
        blocks.push(block);
        if final_block || stop { break final_block; }
    };
    let mut clean_crc = Hasher::new();
    clean_crc.update(&emitter.clean[emitter.clean_start..]);
    Ok(Segment { start_bit, end_bit: bits.position_bits(), marked: emitter.marked, clean: emitter.clean, clean_start: emitter.clean_start, clean_crc, blocks,
        final_block })
}

#[derive(Clone, Copy)]
struct DeflateJob { search_start: usize, search_end: usize, stop_bit: usize, output_limit: usize }

fn run_deflate_job(data: &[u8], job: &DeflateJob) -> Result<Segment> {
    let mut search = job.search_start;
    loop {
        let start = find_dynamic_boundary(data, search, job.search_end)
            .ok_or_else(|| invalid_bit(job.search_start, "no decodable dynamic DEFLATE boundary found near the parallel grid point"))?;
        match decode_segment(data, start, job.stop_bit, job.output_limit) {
            Ok(segment) => return Ok(segment), Err(SegmentError::Budget(error)) => return Err(error),
            Err(SegmentError::Invalid) => search = start.saturating_add(1)
        }
    }
}

fn find_dynamic_boundary(data: &[u8], start_bit: usize, end_bit: usize) -> Option<usize> {
    let end = end_bit.min(data.len().saturating_mul(8));
    let first_byte = start_bit / 8;
    let last_byte = end.div_ceil(8).min(data.len());
    for byte_offset in first_byte..last_byte {
        let low = u16::from(data[byte_offset]);
        let high = data.get(byte_offset + 1).map_or(0, |byte| u16::from(*byte));
        let header_window = low | (high << 8);
        for bit_in_byte in 0..8 {
            let bit = byte_offset * 8 + bit_in_byte;
            if bit < start_bit || bit.saturating_add(13) >= end || ((header_window >> bit_in_byte) & 0b111) != 0b100 { continue; }
            let mut header = Bits::at(data, bit + 3).ok()?;
            let mut validation = header;
            if header.read(5).ok()? > 29 || header.read(5).ok()? > 29 || !valid_precode_shape(&header) { continue; }
            if dynamic_tables(&mut validation).is_ok() { return Some(bit); }
        }
    }
    None
}

fn valid_precode_shape(bits: &Bits<'_>) -> bool {
    const PRECODE_BITS: u8 = 4 + 19 * 3;
    let Some(bits) = bits.peek_u64(PRECODE_BITS) else { return false };
    let count = 4 + (bits & 0b1111) as usize;
    let lengths = bits >> 4;
    let mut counts = [0_u8; 8];
    let mut used = 0_u8;
    for index in 0..count {
        let length = ((lengths >> (index * 3)) & 0b111) as usize;
        if length != 0 {
            counts[length] += 1;
            used += 1;
        }
    }
    if used == 0 { return false; }
    let mut remaining = 1_i16;
    for count in counts.iter().skip(1) { remaining = remaining * 2 - i16::from(*count); if remaining < 0 { return false; } }
    remaining == 0 || used == 1
}

fn resolve_symbols(symbols: &[u16], predecessor: &[u8]) -> Result<Vec<u8>> {
    let mut resolved = Vec::with_capacity(symbols.len());
    if predecessor.len() == WINDOW_SIZE && symbols.len() >= 128 * 1024 {
        let mut lookup = [0_u8; u16::MAX as usize + 1];
        for (value, byte) in lookup[..=u8::MAX as usize].iter_mut().enumerate() { *byte = value as u8; }
        lookup[WINDOW_SIZE..].copy_from_slice(predecessor);
        for (target, &symbol) in resolved.spare_capacity_mut().iter_mut().zip(symbols) { target.write(lookup[symbol as usize]); }
        // SAFETY: the loop initialized one distinct spare-capacity byte per input symbol.
        unsafe { resolved.set_len(symbols.len()) };
    } else {
        let missing = WINDOW_SIZE.saturating_sub(predecessor.len());
        for &symbol in symbols {
            let byte = if symbol <= u8::MAX as u16 { symbol as u8 } else {
                let index = symbol as usize - WINDOW_SIZE;
                if index < missing { return Err(invalid("speculative marker references unavailable predecessor history")); }
                predecessor[index - missing]
            };
            resolved.push(byte);
        }
    }
    Ok(resolved)
}

fn successor_window(segment: &Segment, predecessor: &[u8]) -> Result<Vec<u8>> {
    let clean = segment.clean_output();
    if clean.len() >= WINDOW_SIZE { return Ok(clean[clean.len() - WINDOW_SIZE..].to_vec()); }
    let marked_count = WINDOW_SIZE.saturating_sub(clean.len()).min(segment.marked.len());
    let marked = resolve_symbols(&segment.marked[segment.marked.len() - marked_count..], predecessor)?;
    let keep_predecessor = WINDOW_SIZE.saturating_sub(marked.len() + clean.len()).min(predecessor.len());
    let mut window = Vec::with_capacity(keep_predecessor + marked.len() + clean.len());
    window.extend_from_slice(&predecessor[predecessor.len() - keep_predecessor..]);
    window.extend_from_slice(&marked);
    window.extend_from_slice(clean);
    Ok(window)
}

struct ResolveTask { segment: Segment, predecessor: Vec<u8> }

struct ResolvedSegment { marked: Vec<u8>, clean: Vec<u8>, clean_start: usize, blocks: Vec<Block>, compressed_end_bit: usize, crc: Hasher }

fn resolve_segment(segment: Segment, predecessor: &[u8]) -> Result<ResolvedSegment> {
    let marked = resolve_symbols(&segment.marked, predecessor)?;
    let mut crc = Hasher::new();
    crc.update(&marked);
    crc.combine(&segment.clean_crc);
    Ok(ResolvedSegment { marked, clean: segment.clean, clean_start: segment.clean_start, blocks: segment.blocks, compressed_end_bit: segment.end_bit, crc })
}

struct SegmentCommitter<'a, W: ?Sized, P: ?Sized> {
    member: u32, decoded_base: u64, decoded: u64, output: &'a mut W, crc: Hasher, blocks: Vec<Block>, progress: &'a mut P
}

impl<'a, W: OutputSink + ?Sized, P: FnMut(DecodeProgress) + ?Sized> SegmentCommitter<'a, W, P> {
    fn new(member: u32, decoded_base: u64, output: &'a mut W, progress: &'a mut P) -> Self {
        Self { member, decoded_base, decoded: 0, output, crc: Hasher::new(), blocks: Vec::new(), progress }
    }

    fn into_report(self, source_len: u64, compressed_end_bit: u64, speculative_chunks: u64, fallback_chunks: u64) -> DeflateReport {
        DeflateReport { source_len, compressed_end_bit, decoded_len: self.decoded, crc: self.crc.finalize(), blocks: self.blocks, speculative_chunks,
            fallback_chunks }
    }

    fn commit(&mut self, segment: ResolvedSegment) -> Result<()> {
        let ResolvedSegment { marked, clean, clean_start, mut blocks, compressed_end_bit, crc } = segment;
        let decoded_len = marked.len() + clean.len() - clean_start;
        self.output.write_owned_from(marked, 0)?;
        self.output.write_owned_from(clean, clean_start)?;
        self.crc.combine(&crc);
        for block in &mut blocks {
            block.member = self.member;
            block.decoded_start += self.decoded_base + self.decoded;
        }
        self.decoded = self.decoded.checked_add(decoded_len as u64).ok_or_else(|| invalid("decoded offset overflow"))?;
        self.blocks.append(&mut blocks);
        (self.progress)(DecodeProgress { compressed_bytes: compressed_end_bit.div_ceil(8) as u64, decoded_bytes: self.decoded_base + self.decoded });
        Ok(())
    }

    fn decode_streaming(&mut self, data: &[u8], start_bit: usize, stop_bit: Option<usize>, predecessor: &[u8]) -> Result<(usize, bool, Vec<u8>)> {
        let mut bits = Bits::at(data, start_bit)?;
        let mut emitter = Emitter::with_history(self.output, self.decoded_base, self.decoded, predecessor);
        let final_block = loop {
            let mut block = decode_block(&mut bits, &mut emitter)?;
            block.member = self.member;
            (self.progress)(DecodeProgress { compressed_bytes: block.compressed_end_bit.div_ceil(8), decoded_bytes: emitter.total_decoded() });
            let (final_block, stop) = (block.final_block, stop_bit.is_some_and(|s| bits.position_bits() >= s) && block.kind == BlockKind::DynamicHuffman);
            self.blocks.push(block);
            if final_block || stop { break final_block; }
        };
        let (crc, decoded, window) = emitter.finish_window(!final_block)?;
        self.crc.combine(&crc);
        self.decoded = decoded;
        Ok((bits.position_bits(), final_block, window))
    }
}

#[derive(Clone, Copy)]
pub(crate) struct DeflateStream { pub(crate) start_byte: usize, pub(crate) end_byte: usize, pub(crate) member: u32, pub(crate) decoded_base: u64 }

pub(crate) fn decompress_stream(
    data: &[u8], stream: DeflateStream, output: &mut impl OutputSink, options: DecodeOptions, progress: &mut impl FnMut(DecodeProgress)
) -> Result<DeflateReport> {
    let DeflateStream { start_byte, end_byte, member, decoded_base } = stream;
    let data = data.get(..end_byte).ok_or_else(|| invalid("DEFLATE end exceeds input"))?;
    if start_byte > end_byte { return Err(invalid("DEFLATE start exceeds end")); }
    let source_len = (end_byte - start_byte) as u64;
    let threads = if end_byte - start_byte < MIN_PARALLEL_INPUT { 1 } else { options.resolved_threads() };
    let mut committer = SegmentCommitter::new(member, decoded_base, output, progress);
    let first_stop = (threads > 1).then(|| start_byte.saturating_add(PARALLEL_GRID).min(end_byte) * 8);
    let (next_start, final_block, predecessor) = committer.decode_streaming(data, start_byte * 8, first_stop, &[])?;
    if final_block { return Ok(committer.into_report(source_len, next_start as u64, 0, 0)); }
    if next_start >= end_byte * 8 { return Err(invalid_bit(next_start, "unexpected end of DEFLATE data")); }
    decompress_parallel_stream(data, source_len, threads, options.memory_limit, committer, next_start, predecessor)
}

fn decompress_parallel_stream<W: OutputSink + ?Sized, P: FnMut(DecodeProgress) + ?Sized>(
    data: &[u8], source_len: u64, threads: usize, memory_limit: usize, mut committer: SegmentCommitter<'_, W, P>, mut next_start: usize,
    mut predecessor: Vec<u8>) -> Result<DeflateReport> {
    let end_byte = data.len();
    let horizon = threads.saturating_add(2);
    let parallel_budget = memory_limit.min(PARALLEL_JOB_MEMORY.saturating_mul(horizon));
    let mut jobs = Vec::new();
    let mut grid = next_start / 8;
    while grid < end_byte {
        let key = jobs.len();
        let search_start = if key == 0 { next_start } else { grid * 8 };
        jobs.push(Job { key, reservation: PARALLEL_JOB_MEMORY, payload: DeflateJob { search_start,
                search_end: grid.saturating_add(2 * PARALLEL_GRID).min(end_byte) * 8, stop_bit: grid.saturating_add(PARALLEL_GRID).min(end_byte) * 8,
                output_limit: PARALLEL_OUTPUT_LIMIT } });
        grid = grid.saturating_add(PARALLEL_GRID);
    }

    run_staged_ordered(
        threads, &jobs, PipelineLimits { memory: parallel_budget, active: horizon.saturating_mul(2) }, |job| run_deflate_job(data, job),
        |result| result.as_ref().map_or(0, Segment::retained_bytes), |task: ResolveTask| resolve_segment(task.segment, &task.predecessor), |results| {
            let (mut key, mut resolve_sequence, mut next_resolve) = (0, 0, 0);
            let (mut speculative_chunks, mut fallback_chunks) = (0_u64, 0_u64);
            let mut final_block = false;
            let mut drain_to = |target: usize, results: &mut StagedResults<'_, _, _, _>, committer: &mut SegmentCommitter<'_, W, P>| -> Result<()> {
                while next_resolve < target {
                    committer.commit(results.take_stage(next_resolve)??)?;
                    next_resolve += 1;
                }
                Ok(())
            };

            while !final_block {
                while key < jobs.len() && jobs[key].payload.stop_bit <= next_start { key += 1; }
                if key >= jobs.len() { return Err(invalid_bit(next_start, "unexpected end of DEFLATE data")); }
                results.discard_before(key);
                let estimated_stop = jobs[key].payload.stop_bit;
                let (lease, speculative) = results.take_primary(key)?;
                let accepted = matches!(&speculative, Ok(candidate) if candidate.start_bit == next_start);
                if !accepted {
                    results.retire(lease);
                    fallback_chunks += 1;
                    drain_to(resolve_sequence, results, &mut committer)?;
                    (next_start, final_block, predecessor) = committer.decode_streaming(data, next_start, Some(estimated_stop), &predecessor)?;
                    key += 1;
                    continue;
                }

                speculative_chunks += 1;
                let segment = speculative.unwrap();
                next_start = segment.end_bit;
                final_block = segment.final_block;
                let next_window = successor_window(&segment, &predecessor)?;
                results.submit(resolve_sequence, lease, ResolveTask { segment, predecessor })?;
                predecessor = next_window;
                resolve_sequence += 1;
                key += 1;
                drain_to(resolve_sequence.saturating_sub(threads - 1), results, &mut committer)?;
            }

            drain_to(resolve_sequence, results, &mut committer)?;
            Ok(committer.into_report(source_len, next_start as u64, speculative_chunks, fallback_chunks))
        })
}

fn decode_block(bits: &mut Bits<'_>, emitter: &mut impl DeflateOutput) -> Result<Block> {
    let compressed_start_bit = bits.position_bits() as u64;
    let decoded_start = emitter.total_decoded();
    let final_block = bits.read(1)? != 0;
    let kind = match bits.read(2)? {
        0 => { decode_stored(bits, emitter)?; BlockKind::Stored }
        1 => {
            let (literal, distance) = fixed_tables()?;
            decode_huffman_block(bits, emitter, literal, distance)?;
            BlockKind::FixedHuffman
        }
        2 => {
            let (literal, distance) = dynamic_tables(bits)?;
            decode_huffman_block(bits, emitter, &literal, &distance)?;
            BlockKind::DynamicHuffman
        }
        _ => return Err(invalid_bit(bits.position_bits().saturating_sub(2), "reserved DEFLATE block type")),
    };
    let decoded_end = emitter.total_decoded();
    let compressed_end_bit = bits.position_bits() as u64;
    Ok(Block { member: 0, kind, final_block, compressed_start_bit, compressed_end_bit, decoded_start, decoded_len: decoded_end - decoded_start })
}

fn decode_stored(bits: &mut Bits<'_>, emitter: &mut impl DeflateOutput) -> Result<()> {
    bits.align_byte();
    let length = bits.read(16)? as u16;
    let complement = bits.read(16)? as u16;
    if length != !complement { return Err(invalid_bit(bits.position_bits().saturating_sub(16), "stored-block LEN/NLEN mismatch")); }
    emitter.extend(bits.read_aligned_bytes(length as usize)?)?;
    Ok(())
}

fn decode_huffman_block(bits: &mut Bits<'_>, emitter: &mut impl DeflateOutput, literal: &Huffman, distance: &Huffman) -> Result<()> {
    loop {
        let symbol = literal.decode(bits)?;
        match symbol {
            0..=255 => emitter.emit(symbol as u8)?,
            256 => return Ok(()),
            257..=285 => {
                let length_index = symbol as usize - 257;
                let length = LENGTH_BASE[length_index] + bits.read(LENGTH_EXTRA[length_index])? as usize;
                let distance_symbol = distance.decode(bits)? as usize;
                if distance_symbol >= DISTANCE_BASE.len() {
                    return Err(invalid_bit(bits.position_bits(), format!("invalid distance symbol {distance_symbol}")));
                }
                let distance = DISTANCE_BASE[distance_symbol] + bits.read(DISTANCE_EXTRA[distance_symbol])? as usize;
                emitter.copy(distance, length)?;
            }
            _ => return Err(invalid_bit(bits.position_bits(), format!("invalid literal/length symbol {symbol}"))),
        }
    }
}

fn dynamic_tables(bits: &mut Bits<'_>) -> Result<(Huffman, Huffman)> {
    let literal_count = bits.read(5)? as usize + 257;
    let distance_count = bits.read(5)? as usize + 1;
    let code_count = bits.read(4)? as usize + 4;
    let mut code_lengths = [0_u8; 19];
    for &symbol in &CODE_LENGTH_ORDER[..code_count] { code_lengths[symbol] = bits.read(3)? as u8; }
    let code_table = Huffman::new(&code_lengths)?;
    let total = literal_count + distance_count;
    let mut lengths = Vec::with_capacity(total);
    while lengths.len() < total {
        match code_table.decode(bits)? {
            length @ 0..=15 => lengths.push(length as u8),
            16 => {
                let previous = *lengths.last().ok_or_else(|| invalid_bit(bits.position_bits(), "repeat code 16 has no previous length"))?;
                let count = bits.read(2)? as usize + 3;
                append_lengths(&mut lengths, total, previous, count, bits.position_bits())?;
            }
            17 => {
                let count = bits.read(3)? as usize + 3;
                append_lengths(&mut lengths, total, 0, count, bits.position_bits())?;
            }
            18 => {
                let count = bits.read(7)? as usize + 11;
                append_lengths(&mut lengths, total, 0, count, bits.position_bits())?;
            }
            symbol => return Err(invalid_bit(bits.position_bits(), format!("invalid code-length symbol {symbol}"))),
        }
    }
    if lengths[256] == 0 { return Err(invalid_bit(bits.position_bits(), "literal/length table has no end-of-block symbol")); }
    Ok((Huffman::new(&lengths[..literal_count])?, Huffman::new(&lengths[literal_count..])?))
}

fn append_lengths(lengths: &mut Vec<u8>, total: usize, value: u8, count: usize, bit: usize) -> Result<()> {
    if lengths.len().saturating_add(count) > total { return Err(invalid_bit(bit, "code-length repeat exceeds table")); }
    lengths.resize(lengths.len() + count, value);
    Ok(())
}

fn fixed_tables() -> Result<&'static (Huffman, Huffman)> {
    static TABLES: OnceLock<(Huffman, Huffman)> = OnceLock::new();
    if let Some(tables) = TABLES.get() { return Ok(tables); }
    let mut literal_lengths = [0_u8; 288];
    literal_lengths[..144].fill(8);
    literal_lengths[144..256].fill(9);
    literal_lengths[256..280].fill(7);
    literal_lengths[280..].fill(8);
    let tables = (Huffman::new(&literal_lengths)?, Huffman::new(&[5; 32])?);
    let _ = TABLES.set(tables);
    Ok(TABLES.get().unwrap())
}

#[derive(Clone, Debug)]
struct Huffman {
    // `(bit length << 9) | symbol`, indexed by the next `max_bits` stream bits.
    table: Vec<u16>, max_bits: u8,
}

impl Huffman {
    fn new(lengths: &[u8]) -> Result<Self> {
        let mut counts = [0_u16; MAX_CODE_BITS + 1];
        let mut max_bits = 0_u8;
        for &length in lengths {
            if length as usize > MAX_CODE_BITS { return Err(invalid(format!("Huffman code length {length} exceeds {MAX_CODE_BITS}"))); }
            if length != 0 {
                counts[length as usize] += 1;
                max_bits = max_bits.max(length);
            }
        }
        if max_bits == 0 { return Ok(Self { table: Vec::new(), max_bits: 0 }); }
        let mut remaining = 1_i32;
        for &count in &counts[1..] {
            remaining = (remaining << 1) - i32::from(count);
            if remaining < 0 { return Err(invalid("oversubscribed Huffman table")); }
        }
        let mut next_code = [0_u16; MAX_CODE_BITS + 1];
        let mut code = 0_u16;
        for bits in 1..=MAX_CODE_BITS {
            code = (code + counts[bits - 1]) << 1;
            next_code[bits] = code;
        }
        let mut table = vec![u16::MAX; 1_usize << max_bits];
        for (symbol, &length) in lengths.iter().enumerate() {
            if length == 0 { continue; }
            let canonical = next_code[length as usize];
            next_code[length as usize] += 1;
            let reversed = reverse_low_bits(canonical, length) as usize;
            let suffix_bits = max_bits - length;
            let packed = (u16::from(length) << 9) | symbol as u16;
            for suffix in 0..(1_usize << suffix_bits) { table[reversed | suffix << length] = packed; }
        }
        Ok(Self { table, max_bits })
    }

    #[inline(always)]
    fn decode(&self, bits: &mut Bits<'_>) -> Result<u16> {
        if self.max_bits == 0 { return Err(invalid_bit(bits.position_bits(), "attempted to decode an empty Huffman table")); }
        let remaining = bits.remaining();
        let packed = self.table[bits.peek_up_to(self.max_bits) as usize];
        if packed == u16::MAX { return Err(invalid_bit(bits.position_bits(), "invalid Huffman code")); }
        let length = (packed >> 9) as u8;
        if usize::from(length) > remaining { return Err(invalid_bit(bits.position_bits(), "truncated Huffman code")); }
        bits.drop(length);
        Ok(packed & 0x01ff)
    }
}

fn reverse_low_bits(value: u16, count: u8) -> u16 { value.reverse_bits() >> (u16::BITS as u8 - count) }

#[inline(always)]
fn word_at(data: &[u8], byte: usize) -> u64 {
    if let Some(chunk) = byte.checked_add(8).and_then(|end| data.get(byte..end)) { return u64::from_le_bytes(chunk.try_into().unwrap()); }
    let mut bytes = [0_u8; 8];
    if let Some(tail) = data.get(byte..) { bytes[..tail.len()].copy_from_slice(tail); }
    u64::from_le_bytes(bytes)
}

#[derive(Clone, Copy)]
struct Bits<'a> { data: &'a [u8], bit: usize }

impl<'a> Bits<'a> {
    fn at(data: &'a [u8], bit: usize) -> Result<Self> {
        if bit > data.len().saturating_mul(8) { return Err(invalid_bit(bit, "unexpected end of DEFLATE data")); }
        Ok(Self { data, bit })
    }

    #[inline(always)]
    fn position_bits(&self) -> usize { self.bit }

    #[inline(always)]
    fn remaining(&self) -> usize { self.data.len().saturating_mul(8).saturating_sub(self.bit) }

    #[inline(always)]
    fn peek_up_to(&self, max_bits: u8) -> u32 {
        let count = usize::from(max_bits).min(self.remaining());
        if count == 0 { return 0; }
        ((word_at(self.data, self.bit / 8) >> (self.bit & 7)) & ((1_u64 << count) - 1)) as u32
    }

    #[inline(always)]
    fn peek_u64(&self, count: u8) -> Option<u64> {
        if usize::from(count) > self.remaining() { return None; }
        let (byte, shift) = (self.bit / 8, self.bit & 7);
        let low = word_at(self.data, byte);
        let word = if shift == 0 { low } else { (low >> shift) | (u64::from(self.data.get(byte + 8).copied().unwrap_or(0)) << (64 - shift)) };
        Some(word & if count >= 64 { u64::MAX } else { (1_u64 << count) - 1 })
    }

    #[inline(always)]
    fn drop(&mut self, count: u8) { self.bit += usize::from(count); }

    #[inline(always)]
    fn read(&mut self, count: u8) -> Result<u32> {
        if usize::from(count) > self.remaining() { return Err(invalid_bit(self.bit, "unexpected end of DEFLATE data")); }
        let value = self.peek_up_to(count);
        self.drop(count);
        Ok(value)
    }

    fn align_byte(&mut self) { self.bit = self.bit.saturating_add(7) & !7; }

    fn read_aligned_bytes(&mut self, count: usize) -> Result<&'a [u8]> {
        if self.bit & 7 != 0 { return Err(invalid_bit(self.bit, "internal unaligned byte read")); }
        let start = self.bit / 8;
        let end = start.checked_add(count).ok_or_else(|| invalid("DEFLATE offset overflow"))?;
        let bytes = self.data.get(start..end).ok_or_else(|| invalid_bit(self.bit, "truncated stored block"))?;
        self.bit = end * 8;
        Ok(bytes)
    }
}

trait DeflateOutput {
    fn total_decoded(&self) -> u64;
    fn emit(&mut self, byte: u8) -> Result<()>;
    fn extend(&mut self, bytes: &[u8]) -> Result<()>;
    fn copy(&mut self, distance: usize, length: usize) -> Result<()>;
}

struct Emitter<'a, W: ?Sized> { output: &'a mut W, buffer: Vec<u8>, history_len: usize, crc: Hasher, member_decoded: u64, decoded_base: u64 }

impl<'a, W: OutputSink + ?Sized> Emitter<'a, W> {
    fn with_history(output: &'a mut W, decoded_base: u64, member_decoded: u64, history: &[u8]) -> Self {
        // A flush can overshoot its target by a stored block, which is at most 64 KiB.
        let mut buffer = Vec::with_capacity(HISTORY_COMPACT + 2 * OUTPUT_CHUNK);
        let keep = history.len().min(WINDOW_SIZE);
        buffer.extend_from_slice(&history[history.len() - keep..]);
        Self { output, buffer, history_len: keep, crc: Hasher::new(), member_decoded, decoded_base }
    }

    fn flush_pending(&mut self) -> Result<()> {
        let pending = &self.buffer[self.history_len..];
        if pending.is_empty() { return Ok(()); }
        self.output.write_borrowed(pending)?;
        self.crc.update(pending);
        self.history_len = self.buffer.len();
        if self.buffer.len() >= HISTORY_COMPACT {
            let keep = self.buffer.len().min(WINDOW_SIZE);
            let start = self.buffer.len() - keep;
            self.buffer.copy_within(start.., 0);
            self.buffer.truncate(keep);
            self.history_len = keep;
        }
        Ok(())
    }

    fn finish_window(mut self, keep_window: bool) -> Result<(Hasher, u64, Vec<u8>)> {
        self.flush_pending()?;
        let window = if keep_window { let keep = self.buffer.len().min(WINDOW_SIZE); self.buffer[self.buffer.len() - keep..].to_vec() } else { Vec::new() };
        Ok((self.crc, self.member_decoded, window))
    }
}

impl<W: OutputSink + ?Sized> DeflateOutput for Emitter<'_, W> {
    fn total_decoded(&self) -> u64 { self.decoded_base + self.member_decoded }

    fn emit(&mut self, byte: u8) -> Result<()> {
        self.buffer.push(byte);
        self.member_decoded = self.member_decoded.checked_add(1).ok_or_else(|| invalid("decoded offset overflow"))?;
        if self.buffer.len() - self.history_len >= OUTPUT_CHUNK { self.flush_pending()?; }
        Ok(())
    }

    fn extend(&mut self, bytes: &[u8]) -> Result<()> {
        self.buffer.extend_from_slice(bytes);
        self.member_decoded = self.member_decoded.checked_add(bytes.len() as u64).ok_or_else(|| invalid("decoded offset overflow"))?;
        if self.buffer.len() - self.history_len >= OUTPUT_CHUNK { self.flush_pending()?; }
        Ok(())
    }

    fn copy(&mut self, distance: usize, length: usize) -> Result<()> {
        let available = self.buffer.len().min(WINDOW_SIZE);
        if distance == 0 || distance > available { return Err(invalid(format!("back-reference distance {distance} exceeds {available} available bytes"))); }
        extend_match(&mut self.buffer, distance, length);
        self.member_decoded = self.member_decoded.checked_add(length as u64).ok_or_else(|| invalid("decoded offset overflow"))?;
        if self.buffer.len() - self.history_len >= OUTPUT_CHUNK { self.flush_pending()?; }
        Ok(())
    }
}

fn invalid(message: impl Into<String>) -> Error { Error::InvalidGzip(message.into()) }

fn invalid_bit(bit: usize, message: impl Into<String>) -> Error { invalid(format!("at bit {bit}: {}", message.into())) }
