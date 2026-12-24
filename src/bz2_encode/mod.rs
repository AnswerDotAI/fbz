//! Parallel bzip2 compression.
//!
//! The BWT, MTF/RLE2, and grouped-Huffman implementation is adapted from crabz2 0.4.0 by John Murray under the MIT license included in this folder.

use rle1::Splitter;
use std::mem;
mod bitwriter;
mod bwt;
mod huffman;
mod mtf;
mod rle1;

use std::io::{self, Read, Write};

use bitwriter::BitWriter;

use crate::{
    BLOCK_MAGIC, END_MAGIC, EncodeOptions, Error, Result, combine_stream_crc, crc::Bz2Crc, decoder::GROUP_SIZE, huffman::canonical_codes,
    pipeline::StreamingOrdered,
};

const AUTO_WORKERS: usize = 12;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct EncodeReport { pub input_len: u64, pub output_len: u64, pub blocks: u64 }

struct BlockJob { rle: Vec<u8>, crc: u32, input_len: usize }

struct EncodedBlock { bytes: Vec<u8>, bit_len: usize, crc: u32, input_len: usize }

/// Write a 16-bit map of the groups of 16 bytes in use, then a map of each of those groups.
fn write_symbol_map(output: &mut BitWriter, in_use: &[u8]) {
    let mut groups = [0_u32; 16];
    for &byte in in_use { groups[usize::from(byte >> 4)] |= 0x8000 >> (byte & 15); }
    output.write_bits(16, (0..16).filter(|&group| groups[group] != 0).map(|group| 0x8000 >> group).sum());
    for bits in groups.into_iter().filter(|&bits| bits != 0) { output.write_bits(16, bits); }
}

fn encode_block(job: BlockJob) -> EncodedBlock {
    let (last, origin) = bwt::transform(&job.rle);
    let symbols = mtf::encode(&last);
    let (selectors, lengths) = huffman::build(&symbols.syms, symbols.alpha_size());
    let mut output = BitWriter::with_capacity(job.rle.len() / 2);
    output.write_magic(BLOCK_MAGIC);
    output.write_u32(job.crc);
    output.write_bit(0);
    output.write_bits(24, origin as u32);
    write_symbol_map(&mut output, &symbols.in_use);
    output.write_bits(3, lengths.len() as u32);
    output.write_bits(15, selectors.len() as u32);
    huffman::write_selectors(&mut output, &selectors, lengths.len());
    huffman::write_tables(&mut output, &lengths);
    let codes: Vec<_> = lengths.iter().map(|lengths| canonical_codes(lengths)).collect();
    for (group, &table) in symbols.syms.chunks(GROUP_SIZE).zip(&selectors) {
        let (lengths, codes) = (&lengths[table as usize], &codes[table as usize]);
        for &symbol in group { output.write_bits(lengths[symbol as usize] as u32, codes[symbol as usize]); }
    }
    let (bytes, bit_len) = output.finish_bits();
    EncodedBlock { bytes, bit_len, crc: job.crc, input_len: job.input_len }
}

fn reservation(block_limit: usize) -> usize { block_limit.saturating_mul(32) }

pub struct Encoder<W: Write> {
    output: Option<W>, bits: BitWriter, pipeline: StreamingOrdered<EncodedBlock>, block_limit: usize, reservation: usize, block: Vec<u8>, block_crc: Bz2Crc,
    block_input_len: usize, runs: Splitter, combined_crc: u32, input_len: u64, output_len: u64, blocks: u64
}

impl<W: Write> Encoder<W> {
    pub fn new(output: W, options: EncodeOptions) -> Result<Self> {
        let options = options.validate()?;
        let level = options.level_or(9);
        let block_limit = level as usize * 100_000 - 19;
        let reservation = reservation(block_limit);
        if reservation > options.memory_limit {
            return Err(Error::InvalidConfiguration(format!(
                "bzip2 level {level} compression requires a memory limit of at least {reservation} bytes; choose a lower level or raise --memory-limit"
            )));
        }
        let requested = options.resolved_threads();
        let requested = if options.threads == 0 { requested.min(AUTO_WORKERS) } else { requested };
        let workers = requested.min((options.memory_limit / reservation).max(1));
        let mut encoder = Self { output: Some(output), bits: BitWriter::new(),
            pipeline: StreamingOrdered::new(workers, options.memory_limit, "fbz-bzip2-encode")?, block_limit, reservation,
            block: Vec::with_capacity(block_limit), block_crc: Bz2Crc::new(), block_input_len: 0, runs: Splitter::new(), combined_crc: 0, input_len: 0,
            output_len: 0, blocks: 0 };
        for byte in [b'B', b'Z', b'h', b'0' + level] { encoder.bits.write_u8(byte); }
        encoder.drain_bits()?;
        Ok(encoder)
    }

    fn drain_bits(&mut self) -> Result<()> {
        let bytes = self.bits.drain();
        self.output.as_mut().unwrap().write_all(&bytes)?;
        self.output_len += bytes.len() as u64;
        Ok(())
    }

    fn commit_next(&mut self) -> Result<()> {
        let block = self.pipeline.take_next()?;
        self.bits.write_buffer(&block.bytes, block.bit_len);
        self.drain_bits()?;
        self.combined_crc = combine_stream_crc(self.combined_crc, block.crc);
        self.input_len += block.input_len as u64;
        self.blocks += 1;
        Ok(())
    }

    fn submit_block(&mut self) -> Result<()> {
        if self.block.is_empty() { return Ok(()); }
        while !self.pipeline.can_submit(self.reservation) { self.commit_next()?; }
        let rle = mem::replace(&mut self.block, Vec::with_capacity(self.block_limit));
        let crc = mem::replace(&mut self.block_crc, Bz2Crc::new()).finish();
        let input_len = mem::take(&mut self.block_input_len);
        self.pipeline.submit(self.reservation, move || encode_block(BlockJob { rle, crc, input_len }))
    }

    fn commit_group(&mut self, group: rle1::Group) -> Result<()> {
        if self.block.len() + group.encoded_len() > self.block_limit { self.submit_block()?; }
        group.write_into(&mut self.block);
        self.block_crc.push_repeat(group.byte, group.raw_len);
        self.block_input_len += group.raw_len;
        Ok(())
    }

    pub fn finish(mut self) -> Result<(W, EncodeReport)> {
        if let Some(group) = self.runs.finish() { self.commit_group(group)?; }
        self.submit_block()?;
        while self.pipeline.has_pending() { self.commit_next()?; }
        self.bits.write_magic(END_MAGIC);
        self.bits.write_u32(self.combined_crc);
        let trailing = mem::take(&mut self.bits).finish();
        self.output.as_mut().unwrap().write_all(&trailing)?;
        self.output.as_mut().unwrap().flush()?;
        self.output_len += trailing.len() as u64;
        let report = EncodeReport { input_len: self.input_len, output_len: self.output_len, blocks: self.blocks };
        Ok((self.output.take().unwrap(), report))
    }
}

impl<W: Write> Write for Encoder<W> {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        for &byte in bytes { if let Some(group) = self.runs.push(byte) { self.commit_group(group).map_err(Error::into_io)?; } }
        Ok(bytes.len())
    }

    fn flush(&mut self) -> io::Result<()> { self.drain_bits().map_err(Error::into_io)?; self.output.as_mut().unwrap().flush() }
}

pub fn compress(data: &[u8], options: EncodeOptions) -> Result<Vec<u8>> {
    let mut output = Vec::new();
    compress_to_writer(&mut io::Cursor::new(data), &mut output, options)?;
    Ok(output)
}

pub fn compress_to_writer(input: &mut impl Read, output: &mut impl Write, options: EncodeOptions) -> Result<EncodeReport> {
    let mut encoder = Encoder::new(output, options)?;
    io::copy(input, &mut encoder)?;
    let (_, report) = encoder.finish()?;
    Ok(report)
}
