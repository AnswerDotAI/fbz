use std::{hash::Hasher as _, io::{self, Write}, mem};

use twox_hash::XxHash32;

use crate::{
    EncodeOptions, Error, Result, lz4::{BLOCK_MAX_SIZES, FLG_BLOCK_INDEPENDENT, FLG_CONTENT_CHECKSUM, FLG_VERSION, FRAME_MAGIC, UNCOMPRESSED_BIT, xxhash32},
    matchfinder::{HashChain, LatestMatch, match_length}, pipeline::StreamingOrdered
};

const WINDOW_SIZE: usize = u16::MAX as usize;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct EncodeReport { pub input_len: u64, pub output_len: u64, pub blocks: u64 }

fn invalid(message: impl Into<String>) -> Error { Error::InvalidConfiguration(message.into()) }

fn chain_depth(level: u8) -> usize { match level { 7 => 4, 8 => 16, 9 => 64, _ => unreachable!() } }

fn write_length(output: &mut Vec<u8>, mut length: usize) {
    while length >= 255 {
        output.push(255);
        length -= 255;
    }
    output.push(length as u8);
}

fn write_sequence(output: &mut Vec<u8>, literals: &[u8], distance: usize, match_length: usize) {
    let literal_nibble = literals.len().min(15);
    let match_base = match_length - 4;
    let match_nibble = match_base.min(15);
    output.push(((literal_nibble << 4) | match_nibble) as u8);
    if literals.len() >= 15 { write_length(output, literals.len() - 15); }
    output.extend_from_slice(literals);
    output.extend_from_slice(&(distance as u16).to_le_bytes());
    if match_base >= 15 { write_length(output, match_base - 15); }
}

fn write_last_literals(output: &mut Vec<u8>, literals: &[u8]) {
    let literal_nibble = literals.len().min(15);
    output.push((literal_nibble << 4) as u8);
    if literals.len() >= 15 { write_length(output, literals.len() - 15); }
    output.extend_from_slice(literals);
}

fn compress_block_with<const ADAPTIVE_SKIP: bool, T>(
    input: &[u8], mut finder: T, mut find: impl FnMut(&mut T, usize, usize) -> Option<(usize, usize)>, mut insert: impl FnMut(&mut T, usize)) -> Vec<u8> {
    let mut output = Vec::with_capacity(input.len() / 2);
    let (mut anchor, mut position) = (0, 0);
    while position + 12 <= input.len() {
        let Some((mut length, distance)) = find(&mut finder, position, input.len() - position - 5) else {
            position += if ADAPTIVE_SKIP { 1 + ((position - anchor) >> 6) } else { 1 };
            continue;
        };
        let mut candidate = position - distance;
        while position > anchor && candidate > 0 && input[position - 1] == input[candidate - 1] {
            position -= 1;
            candidate -= 1;
            length += 1;
        }
        write_sequence(&mut output, &input[anchor..position], distance, length);
        let end = position + length;
        if end >= 2 { insert(&mut finder, end - 2); }
        position = end;
        anchor = end;
    }
    write_last_literals(&mut output, &input[anchor..]);
    output
}

fn compress_block(input: &[u8], level: u8) -> Vec<u8> {
    if level <= 6 {
        compress_block_with::<true, _>(
            input, LatestMatch::new(WINDOW_SIZE),
            |finder, pos, max_len| finder.insert_and_find(input, pos).map(|c| (match_length(input, pos, c, max_len), pos - c)),
            |finder, pos| finder.insert(input, pos))
    } else {
        let max_chain = chain_depth(level);
        compress_block_with::<false, _>(input, HashChain::new(input.len(), WINDOW_SIZE), |finder, pos, max_len| {
            let (len, dist) = finder.best_match(input, pos, max_len, 4, max_chain);
            if len == 0 { finder.insert(input, pos); None } else { Some((len, dist)) }
        }, |finder, pos| finder.insert(input, pos))
    }
}

struct Block { bytes: Vec<u8>, input_len: usize, stored: bool }

fn encode_block(input: Vec<u8>, level: u8) -> Block {
    let input_len = input.len();
    let encoded = compress_block(&input, level);
    if encoded.len() < input.len() { Block { bytes: encoded, input_len, stored: false } } else { Block { bytes: input, input_len, stored: true } }
}

fn reservation(block_size: usize) -> usize { block_size.saturating_mul(6).saturating_add((1 << 16) * size_of::<u32>()) }

fn selected_block_size(memory_limit: usize) -> Result<(u8, usize)> {
    if let Some(&choice) = BLOCK_MAX_SIZES.iter().rev().find(|&&(_, size)| reservation(size) <= memory_limit) { return Ok(choice); }
    Err(invalid(format!("compression memory limit must be at least {} bytes", reservation(BLOCK_MAX_SIZES[0].1))))
}

pub struct Encoder<W: Write> {
    output: W, pipeline: StreamingOrdered<Block>, level: u8, buffer: Vec<u8>, block_size: usize, content_hash: XxHash32, input_len: u64, output_len: u64,
    blocks: u64
}

impl<W: Write> Encoder<W> {
    pub fn new(mut output: W, options: EncodeOptions) -> Result<Self> {
        let options = options.validate()?;
        let level = options.level_or(1);
        let (bd_code, block_size) = selected_block_size(options.memory_limit)?;
        let pipeline = StreamingOrdered::new(options.resolved_threads(), options.memory_limit, reservation(block_size), "fbz-lz4-encode")?;
        let flg = FLG_VERSION | FLG_BLOCK_INDEPENDENT | FLG_CONTENT_CHECKSUM;
        let bd = bd_code << 4;
        let checksum = (xxhash32(&[flg, bd]) >> 8) as u8;
        let [m0, m1, m2, m3] = FRAME_MAGIC.to_le_bytes();
        output.write_all(&[m0, m1, m2, m3, flg, bd, checksum])?;
        Ok(Self { output, pipeline, level, buffer: Vec::new(), block_size, content_hash: XxHash32::with_seed(0), input_len: 0, output_len: 7, blocks: 0 })
    }

    fn commit_next(&mut self) -> Result<()> {
        let block = self.pipeline.take_next()?;
        let mut size = block.bytes.len() as u32;
        if block.stored { size |= UNCOMPRESSED_BIT; }
        self.output.write_all(&size.to_le_bytes())?;
        self.output.write_all(&block.bytes)?;
        self.input_len += block.input_len as u64;
        self.output_len += 4 + block.bytes.len() as u64;
        self.blocks += 1;
        Ok(())
    }

    fn submit_buffer(&mut self, drain: bool) -> Result<()> {
        if self.buffer.is_empty() { return Ok(()); }
        while !self.pipeline.can_submit() { self.commit_next()?; }
        let input = mem::take(&mut self.buffer);
        let level = self.level;
        self.pipeline.submit(drain, move || encode_block(input, level))
    }

    fn flush_blocks(&mut self) -> Result<()> {
        self.submit_buffer(true)?;
        while self.pipeline.has_pending() { self.commit_next()?; }
        Ok(())
    }

    pub fn finish(mut self) -> Result<(W, EncodeReport)> {
        self.flush_blocks()?;
        self.output.write_all(&0_u32.to_le_bytes())?;
        self.output.write_all(&(self.content_hash.finish() as u32).to_le_bytes())?;
        self.output.flush()?;
        self.output_len += 8;
        let report = EncodeReport { input_len: self.input_len, output_len: self.output_len, blocks: self.blocks };
        Ok((self.output, report))
    }
}

impl<W: Write> Write for Encoder<W> {
    fn write(&mut self, mut bytes: &[u8]) -> io::Result<usize> {
        let total = bytes.len();
        self.content_hash.write(bytes);
        while !bytes.is_empty() {
            if self.buffer.is_empty() { self.buffer.reserve(bytes.len().min(self.block_size)); }
            let take = bytes.len().min(self.block_size - self.buffer.len());
            self.buffer.extend_from_slice(&bytes[..take]);
            bytes = &bytes[take..];
            if self.buffer.len() == self.block_size { self.submit_buffer(false)?; }
        }
        Ok(total)
    }

    fn flush(&mut self) -> io::Result<()> { self.flush_blocks()?; self.output.flush() }
}
