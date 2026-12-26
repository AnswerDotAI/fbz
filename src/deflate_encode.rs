use std::{io::{self, Read, Write}, mem};

use crc32fast::Hasher;

use crate::{
    EncodeOptions, Error, Result, deflate::{CODE_LENGTH_ORDER, DISTANCE_BASE, DISTANCE_EXTRA, LENGTH_BASE, LENGTH_EXTRA},
    huffman::{canonical_codes, code_lengths}, matchfinder::HashChain, pipeline::StreamingOrdered
};

const WINDOW_SIZE: usize = 32 * 1024;
const TARGET_SEGMENT_SIZE: usize = 1024 * 1024;
const MIN_SEGMENT_SIZE: usize = 64 * 1024;
const MAX_MATCH: usize = 258;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct EncodeReport { pub input_len: u64, pub output_len: u64, pub crc: u32 }

struct BitWriter { bytes: Vec<u8>, pending: u64, bits: u8 }

impl BitWriter {
    fn new(capacity: usize) -> Self { Self { bytes: Vec::with_capacity(capacity), pending: 0, bits: 0 } }

    fn write_bits(&mut self, value: u32, count: u8) {
        debug_assert!(count <= 24);
        self.pending |= u64::from(value) << self.bits;
        self.bits += count;
        while self.bits >= 8 {
            self.bytes.push(self.pending as u8);
            self.pending >>= 8;
            self.bits -= 8;
        }
    }

    fn align_zero(&mut self) {
        if self.bits != 0 {
            self.bytes.push(self.pending as u8);
            self.pending = 0;
            self.bits = 0;
        }
    }

    fn write_aligned(&mut self, bytes: &[u8]) {
        debug_assert_eq!(self.bits, 0);
        self.bytes.extend_from_slice(bytes);
    }

    fn finish_aligned(mut self) -> Vec<u8> { self.align_zero(); self.bytes }
}

const fn reverse_code(code: u16, bits: u8) -> u16 { code.reverse_bits() >> (16 - bits) }

const FIXED_LIT: ([u16; 286], [u8; 286]) = {
    let (mut codes, mut lengths) = ([0; 286], [8; 286]);
    let mut i = 0;
    while i < 286 {
        let (code, len) = match i {
            0..=143 => (0x30 + i as u16, 8), 144..=255 => (0x190 + (i - 144) as u16, 9), 256..=279 => ((i - 256) as u16, 7), _ => (0xc0 + (i - 280) as u16, 8)
        };
        (codes[i], lengths[i]) = (reverse_code(code, len), len);
        i += 1;
    }
    (codes, lengths)
};

const FIXED_DIST: ([u16; 30], [u8; 30]) = {
    let mut codes = [0; 30];
    let mut i = 0;
    while i < 30 {
        codes[i] = reverse_code(i as u16, 5);
        i += 1;
    }
    (codes, [5; 30])
};

fn symbol_for(value: usize, bases: &[usize], extras: &[u8]) -> (usize, u32, u8) {
    for index in (0..bases.len()).rev() { if value >= bases[index] { return (index, (value - bases[index]) as u32, extras[index]); } }
    unreachable!()
}

#[derive(Clone, Copy)]
enum Token { Literal(u8), Match { length: u16, distance: u16 } }

fn chain_depth(level: u8) -> usize { match level { 1 => 4, 2 => 8, 3 => 16, 4 => 32, 5 => 48, 6 => 64, 7 => 96, 8 => 192, 9 => 384, _ => unreachable!() } }

fn sync_boundary(output: &mut BitWriter) {
    output.write_bits(0, 3);
    output.align_zero();
    output.write_aligned(&[0, 0, 0xff, 0xff]);
}

fn tokenize(bytes: &[u8], prefix_len: usize, level: u8) -> Vec<Token> {
    let mut tokens = Vec::with_capacity(bytes.len() - prefix_len);
    let max_chain = chain_depth(level);
    let mut finder = HashChain::new(bytes.len(), WINDOW_SIZE, max_chain);
    let dictionary_start = prefix_len.saturating_sub(WINDOW_SIZE);
    for position in dictionary_start..prefix_len { finder.insert(bytes, position); }
    let mut position = prefix_len;
    while position < bytes.len() {
        let (length, distance) = finder.best_match(bytes, position, MAX_MATCH, 3, max_chain);
        if length == 0 {
            tokens.push(Token::Literal(bytes[position]));
            finder.insert(bytes, position);
            position += 1;
        } else {
            finder.insert(bytes, position);
            if level >= 4 && position + 1 < bytes.len() {
                let (next_length, _) = finder.best_match(bytes, position + 1, MAX_MATCH, 3, max_chain / 2);
                if next_length > length + 1 {
                    tokens.push(Token::Literal(bytes[position]));
                    position += 1;
                    continue;
                }
            }
            tokens.push(Token::Match { length: length as u16, distance: distance as u16 });
            let end = position + length;
            position += 1;
            while position < end {
                finder.insert(bytes, position);
                position += 1;
            }
        }
    }
    tokens
}

fn ensure_two(frequencies: &mut [u32]) {
    let mut nonzero = frequencies.iter().enumerate().filter_map(|(symbol, &frequency)| (frequency != 0).then_some(symbol));
    let Some(first) = nonzero.next() else {
        frequencies[0] = 1;
        frequencies[1] = 1;
        return;
    };
    if nonzero.next().is_none() { frequencies[usize::from(first == 0)] = 1; }
}

/// DEFLATE writes each code from its highest bit, into bytes that fill from their lowest.
fn huffman_codes(lengths: &[u8]) -> Vec<u16> {
    canonical_codes(lengths).into_iter().zip(lengths).map(|(code, &length)| if length == 0 { 0 } else { reverse_code(code as u16, length) }).collect()
}

fn frequencies(tokens: &[Token]) -> ([u32; 286], [u32; 30]) {
    let mut literals = [0_u32; 286];
    let mut distances = [0_u32; 30];
    for token in tokens {
        match *token {
            Token::Literal(byte) => literals[byte as usize] += 1,
            Token::Match { length, distance } => {
                let (length_symbol, _, _) = symbol_for(length as usize, &LENGTH_BASE, &LENGTH_EXTRA);
                let (distance_symbol, _, _) = symbol_for(distance as usize, &DISTANCE_BASE, &DISTANCE_EXTRA);
                literals[257 + length_symbol] += 1;
                distances[distance_symbol] += 1;
            }
        }
    }
    literals[256] += 1;
    (literals, distances)
}

fn encoded_bytes(bits: usize) -> usize { (bits + 3).div_ceil(8) + 4 }

fn token_bits(lit_freq: &[u32; 286], dist_freq: &[u32; 30], lit_lengths: &[u8], dist_lengths: &[u8]) -> usize {
    let lits: usize = lit_freq.iter().enumerate()
        .map(|(s, &f)| f as usize * (usize::from(lit_lengths[s]) + if s >= 257 { usize::from(LENGTH_EXTRA[s - 257]) } else { 0 })).sum();
    let dists: usize = dist_freq.iter().enumerate().map(|(s, &f)| f as usize * (usize::from(dist_lengths[s]) + usize::from(DISTANCE_EXTRA[s]))).sum();
    lits + dists
}

fn write_code(output: &mut BitWriter, symbol: usize, codes: &[u16], lengths: &[u8]) { output.write_bits(u32::from(codes[symbol]), lengths[symbol]); }

fn write_tokens(mut output: BitWriter, tokens: &[Token], lit_codes: &[u16], lit_lengths: &[u8], dist_codes: &[u16], dist_lengths: &[u8]) -> Vec<u8> {
    for &token in tokens {
        match token {
            Token::Literal(byte) => write_code(&mut output, byte as usize, lit_codes, lit_lengths),
            Token::Match { length, distance } => {
                let (length_symbol, length_extra, length_bits) = symbol_for(length as usize, &LENGTH_BASE, &LENGTH_EXTRA);
                write_code(&mut output, 257 + length_symbol, lit_codes, lit_lengths);
                output.write_bits(length_extra, length_bits);
                let (distance_symbol, distance_extra, distance_bits) = symbol_for(distance as usize, &DISTANCE_BASE, &DISTANCE_EXTRA);
                write_code(&mut output, distance_symbol, dist_codes, dist_lengths);
                output.write_bits(distance_extra, distance_bits);
            }
        }
    }
    write_code(&mut output, 256, lit_codes, lit_lengths);
    sync_boundary(&mut output);
    output.finish_aligned()
}

fn encode_stored(bytes: &[u8]) -> Vec<u8> {
    let mut output = BitWriter::new(bytes.len() + bytes.len().div_ceil(u16::MAX as usize) * 5);
    for chunk in bytes.chunks(u16::MAX as usize) {
        output.write_bits(0, 3);
        output.align_zero();
        let length = chunk.len() as u16;
        output.write_aligned(&length.to_le_bytes());
        output.write_aligned(&(!length).to_le_bytes());
        output.write_aligned(chunk);
    }
    output.finish_aligned()
}

struct Segment { encoded: Vec<u8>, input_len: usize, crc: Hasher }

fn encode_segment(buffer: Vec<u8>, prefix_len: usize, level: u8) -> Segment {
    let plain = &buffer[prefix_len..];
    let tokens = tokenize(&buffer, prefix_len, level);
    let (raw_lit_freq, raw_dist_freq) = frequencies(&tokens);
    let fixed_bytes = encoded_bytes(3 + token_bits(&raw_lit_freq, &raw_dist_freq, &FIXED_LIT.1, &FIXED_DIST.1));
    let stored_bytes = plain.len() + plain.len().div_ceil(u16::MAX as usize) * 5;

    let (mut lit_freq, mut dist_freq) = (raw_lit_freq, raw_dist_freq);
    ensure_two(&mut lit_freq);
    ensure_two(&mut dist_freq);
    let lit_lengths = code_lengths(&lit_freq, 15);
    let dist_lengths = code_lengths(&dist_freq, 15);
    let lit_count = lit_lengths.iter().rposition(|&length| length != 0).unwrap().max(256) + 1;
    let dist_count = dist_lengths.iter().rposition(|&length| length != 0).unwrap() + 1;
    let mut raw_cl_freq = [0_u32; 19];
    for &length in lit_lengths[..lit_count].iter().chain(&dist_lengths[..dist_count]) { raw_cl_freq[length as usize] += 1; }
    let mut cl_freq = raw_cl_freq;
    ensure_two(&mut cl_freq);
    let cl_lengths = code_lengths(&cl_freq, 7);
    let cl_count = CODE_LENGTH_ORDER.iter().rposition(|&symbol| cl_lengths[symbol] != 0).unwrap().max(3) + 1;
    let cl_bits: usize = raw_cl_freq.iter().enumerate().map(|(symbol, &freq)| freq as usize * usize::from(cl_lengths[symbol])).sum();
    let dynamic_bytes = encoded_bytes(17 + 3 * cl_count + cl_bits + token_bits(&raw_lit_freq, &raw_dist_freq, &lit_lengths, &dist_lengths));

    let encoded = if stored_bytes <= dynamic_bytes.min(fixed_bytes) { encode_stored(plain) }
    else if dynamic_bytes < fixed_bytes {
        let (lit_codes, dist_codes, cl_codes) = (huffman_codes(&lit_lengths), huffman_codes(&dist_lengths), huffman_codes(&cl_lengths));
        let mut output = BitWriter::new(dynamic_bytes);
        output.write_bits(0b100, 3);
        output.write_bits((lit_count - 257) as u32, 5);
        output.write_bits((dist_count - 1) as u32, 5);
        output.write_bits((cl_count - 4) as u32, 4);
        for &symbol in &CODE_LENGTH_ORDER[..cl_count] { output.write_bits(u32::from(cl_lengths[symbol]), 3); }
        for &length in lit_lengths[..lit_count].iter().chain(&dist_lengths[..dist_count]) { write_code(&mut output, length as usize, &cl_codes, &cl_lengths); }
        write_tokens(output, &tokens, &lit_codes, &lit_lengths, &dist_codes, &dist_lengths)
    } else {
        let mut output = BitWriter::new(fixed_bytes);
        output.write_bits(0b010, 3);
        write_tokens(output, &tokens, &FIXED_LIT.0, &FIXED_LIT.1, &FIXED_DIST.0, &FIXED_DIST.1)
    };
    debug_assert_eq!(encoded.len(), stored_bytes.min(dynamic_bytes).min(fixed_bytes));
    let mut crc = Hasher::new();
    crc.update(plain);
    Segment { encoded, input_len: plain.len(), crc }
}

fn reservation(segment_size: usize) -> usize { (segment_size + WINDOW_SIZE).saturating_mul(6).saturating_add((1 << 16) * size_of::<usize>()) }

fn segment_size(memory_limit: usize) -> Result<usize> {
    let mut size = TARGET_SEGMENT_SIZE;
    while size > MIN_SEGMENT_SIZE && reservation(size) > memory_limit { size /= 2; }
    if reservation(size) > memory_limit {
        return Err(Error::InvalidConfiguration(format!("compression memory limit must be at least {} bytes", reservation(size))));
    }
    Ok(size)
}

pub(crate) fn validate_options(options: EncodeOptions) -> Result<EncodeOptions> {
    let options = options.validate()?;
    segment_size(options.memory_limit)?;
    Ok(options)
}

fn final_block() -> Vec<u8> {
    let mut output = BitWriter::new(5);
    output.write_bits(1, 3);
    output.align_zero();
    output.write_aligned(&[0, 0, 0xff, 0xff]);
    output.finish_aligned()
}

pub(crate) fn compress_bytes_serial(data: &[u8], level: u8) -> (Vec<u8>, EncodeReport) {
    let mut output = Vec::with_capacity(data.len() / 2);
    let mut crc = Hasher::new();
    let mut previous = Vec::new();
    for chunk in data.chunks(TARGET_SEGMENT_SIZE) {
        let mut buffer = Vec::with_capacity(previous.len() + chunk.len());
        buffer.extend_from_slice(&previous);
        buffer.extend_from_slice(chunk);
        let segment = encode_segment(buffer, previous.len(), level);
        output.extend_from_slice(&segment.encoded);
        crc.combine(&segment.crc);
        let keep = chunk.len().min(WINDOW_SIZE);
        if chunk.len() >= WINDOW_SIZE {
            previous.clear();
            previous.extend_from_slice(&chunk[chunk.len() - keep..]);
        } else {
            previous.extend_from_slice(chunk);
            if previous.len() > WINDOW_SIZE {
                let discard = previous.len() - WINDOW_SIZE;
                previous.copy_within(discard.., 0);
                previous.truncate(WINDOW_SIZE);
            }
        }
    }
    output.extend_from_slice(&final_block());
    let report = EncodeReport { input_len: data.len() as u64, output_len: output.len() as u64, crc: crc.finalize() };
    (output, report)
}

pub struct Encoder<W: Write> {
    output: Option<W>, options: EncodeOptions, pipeline: StreamingOrdered<Result<Segment>>, buffer: Vec<u8>, prefix_len: usize, segment_size: usize,
    reservation: usize, crc: Hasher, input_len: u64, output_len: u64
}

impl<W: Write> Encoder<W> {
    pub fn new(output: W, options: EncodeOptions) -> Result<Self> {
        let options = validate_options(options)?;
        let options = EncodeOptions { level: Some(options.level_or(6)), ..options };
        let segment_size = segment_size(options.memory_limit)?;
        let reservation = reservation(segment_size);
        let workers = options.resolved_threads().min((options.memory_limit / reservation).max(1));
        Ok(Self { output: Some(output), options, pipeline: StreamingOrdered::new(workers, options.memory_limit, "fbz-deflate")?,
            buffer: Vec::with_capacity(segment_size + WINDOW_SIZE), prefix_len: 0, segment_size, reservation, crc: Hasher::new(), input_len: 0, output_len: 0 })
    }

    fn commit_next(&mut self) -> Result<()> {
        let segment = self.pipeline.take_next()??;
        self.output.as_mut().unwrap().write_all(&segment.encoded)?;
        self.crc.combine(&segment.crc);
        self.input_len += segment.input_len as u64;
        self.output_len += segment.encoded.len() as u64;
        Ok(())
    }

    fn submit_buffer(&mut self) -> Result<()> {
        if self.buffer.len() == self.prefix_len { return Ok(()); }
        while !self.pipeline.can_submit(self.reservation) { self.commit_next()?; }
        let mut next = Vec::with_capacity(self.segment_size + WINDOW_SIZE);
        let keep = self.buffer.len().min(WINDOW_SIZE);
        next.extend_from_slice(&self.buffer[self.buffer.len() - keep..]);
        let buffer = mem::replace(&mut self.buffer, next);
        let prefix_len = self.prefix_len;
        let level = self.options.level.unwrap();
        self.prefix_len = keep;
        self.pipeline.submit(self.reservation, move || Ok(encode_segment(buffer, prefix_len, level)))
    }

    fn flush_segments(&mut self) -> Result<()> {
        self.submit_buffer()?;
        while self.pipeline.has_pending() { self.commit_next()?; }
        Ok(())
    }

    pub fn finish(mut self) -> Result<(W, EncodeReport)> {
        self.flush_segments()?;
        let final_block = final_block();
        let output = self.output.as_mut().unwrap();
        output.write_all(&final_block)?;
        output.flush()?;
        self.output_len += final_block.len() as u64;
        let report = EncodeReport { input_len: self.input_len, output_len: self.output_len, crc: self.crc.finalize() };
        Ok((self.output.take().unwrap(), report))
    }
}

impl<W: Write> Write for Encoder<W> {
    fn write(&mut self, mut bytes: &[u8]) -> io::Result<usize> {
        let total = bytes.len();
        while !bytes.is_empty() {
            let used = self.buffer.len() - self.prefix_len;
            let take = bytes.len().min(self.segment_size - used);
            self.buffer.extend_from_slice(&bytes[..take]);
            bytes = &bytes[take..];
            if self.buffer.len() - self.prefix_len == self.segment_size { self.submit_buffer().map_err(Error::into_io)?; }
        }
        Ok(total)
    }

    fn flush(&mut self) -> io::Result<()> { self.flush_segments().map_err(Error::into_io)?; self.output.as_mut().unwrap().flush() }
}

pub fn compress_to_writer(input: &mut impl Read, output: &mut impl Write, options: EncodeOptions) -> Result<EncodeReport> {
    let mut encoder = Encoder::new(output, options)?;
    io::copy(input, &mut encoder)?;
    let (_, report) = encoder.finish()?;
    Ok(report)
}
