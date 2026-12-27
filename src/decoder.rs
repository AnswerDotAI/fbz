use crate::{DecodeError, Error, Result, bz2_crc32, format::BLOCK_MAGIC};

pub const MAX_ENCODED_BLOCK: usize = 900_000;
/// Five encoded bytes can stand for 259: four equal bytes, then a count of up to 255 more.
pub const MAX_DECODED_BLOCK: usize = MAX_ENCODED_BLOCK / 5 * 259 + 4;
const MAX_CODE_LEN: usize = 20;
/// Symbols coded with each selected table.
pub(crate) const GROUP_SIZE: usize = 50;
const LUT_BITS: u8 = 12;
const LUT_SIZE: usize = 1 << LUT_BITS;

pub(crate) struct Bits<'a> { data: &'a [u8], bit: usize }

impl<'a> Bits<'a> {
    pub fn at(data: &'a [u8], bit: u64) -> Result<Self> {
        let bit = usize::try_from(bit).map_err(|_| Error::Decode { bit_offset: u64::MAX, source: DecodeError::Truncated })?;
        if bit > data.len().saturating_mul(8) { return Err(Error::Decode { bit_offset: bit as u64, source: DecodeError::Truncated }); }
        Ok(Self { data, bit })
    }

    #[inline]
    pub fn position(&self) -> u64 { self.bit as u64 }

    #[inline]
    fn remaining(&self) -> usize { self.data.len().saturating_mul(8).saturating_sub(self.bit) }

    #[inline]
    fn peek(&self, count: u8) -> Result<u32> {
        let count = usize::from(count);
        if count > self.remaining() { return Err(Error::Decode { bit_offset: self.position(), source: DecodeError::Truncated }); }
        let byte = self.bit >> 3;
        let offset = self.bit & 7;
        if byte + 8 <= self.data.len() {
            let word = u64::from_be_bytes(self.data[byte..byte + 8].try_into().unwrap());
            return Ok(((word << offset) >> (64 - count)) as u32);
        }
        let stop = (self.bit + count).div_ceil(8);
        let mut word = 0_u64;
        for &value in &self.data[byte..stop] { word = (word << 8) | u64::from(value); }
        let available = (stop - byte) * 8;
        Ok(((word >> (available - offset - count)) & ((1_u64 << count) - 1)) as u32)
    }

    #[inline]
    pub fn read(&mut self, count: u8) -> Result<u32> {
        if count == 0 { return Ok(0); }
        let value = self.peek(count)?;
        self.bit += usize::from(count);
        Ok(value)
    }

    #[inline]
    pub fn bit(&mut self) -> Result<bool> { Ok(self.read(1)? != 0) }

    #[inline]
    fn skip(&mut self, count: u8) { self.bit += usize::from(count); }

    #[inline]
    pub fn magic(&mut self) -> Result<u64> { Ok((u64::from(self.read(24)?) << 24) | u64::from(self.read(24)?)) }
}

struct Huffman { min_len: u8, max_len: u8, limit: [i32; MAX_CODE_LEN + 1], base: [i32; MAX_CODE_LEN + 1], symbols: Vec<u16>, lut: Box<[u32; LUT_SIZE]> }

impl Huffman {
    fn build(lengths: &[u8], bit_offset: u64) -> Result<Self> {
        let min_len = *lengths.iter().min().ok_or_else(|| decode_error(bit_offset, DecodeError::InvalidHuffman))?;
        let max_len = *lengths.iter().max().unwrap();
        if min_len == 0 || usize::from(max_len) > MAX_CODE_LEN { return Err(decode_error(bit_offset, DecodeError::InvalidHuffman)); }

        let mut counts = [0_u32; MAX_CODE_LEN + 1];
        for &length in lengths { counts[usize::from(length)] += 1; }
        let mut next_code = [0_u32; MAX_CODE_LEN + 1];
        let mut base = [0_i32; MAX_CODE_LEN + 1];
        let mut limit = [0_i32; MAX_CODE_LEN + 1];
        let (mut code, mut first) = (0_u32, 0_u32);
        for length in usize::from(min_len)..=usize::from(max_len) {
            // Symbols of each length occupy one contiguous range in canonical order.
            next_code[length] = code;
            base[length] = code as i32 - first as i32;
            code += counts[length];
            if code > 1_u32 << length { return Err(decode_error(bit_offset, DecodeError::InvalidHuffman)); }
            limit[length] = code as i32 - 1;
            first += counts[length];
            code <<= 1;
        }

        let mut symbols = vec![0; lengths.len()];
        let mut lut = Box::new([0_u32; LUT_SIZE]);
        for (symbol, &length) in lengths.iter().enumerate() {
            let canonical = next_code[usize::from(length)];
            next_code[usize::from(length)] += 1;
            symbols[(canonical as i32 - base[usize::from(length)]) as usize] = symbol as u16;
            if length <= LUT_BITS {
                let fill = 1_usize << (LUT_BITS - length);
                let start = canonical as usize * fill;
                let entry = (u32::from(length) << 16) | symbol as u32;
                lut[start..start + fill].fill(entry);
            }
        }
        Ok(Self { min_len, max_len, limit, base, symbols, lut })
    }

    #[inline]
    fn decode(&self, bits: &mut Bits<'_>) -> Result<usize> {
        if bits.remaining() >= usize::from(LUT_BITS) {
            let entry = self.lut[bits.peek(LUT_BITS)? as usize];
            let length = (entry >> 16) as u8;
            if length != 0 { bits.skip(length); return Ok((entry & 0xffff) as usize); }
        }

        let mut length = self.min_len;
        let mut code = bits.read(length)? as i32;
        loop {
            if code <= self.limit[usize::from(length)] {
                let index = code - self.base[usize::from(length)];
                if index >= 0 && let Some(&symbol) = self.symbols.get(index as usize) { return Ok(usize::from(symbol)); }
                return Err(decode_error(bits.position(), DecodeError::InvalidHuffman));
            }
            if length == self.max_len { return Err(decode_error(bits.position(), DecodeError::InvalidHuffman)); }
            length += 1;
            code = (code << 1) | bits.read(1)? as i32;
        }
    }
}

/// Decodes bzip2 blocks, reusing its working memory from one to the next.
#[derive(Default)]
pub(crate) struct Decoder { tt: Vec<u32> }

/// `encoded_len` is the size that a stream's level limits, before the final run-length decoding. `decoded_len` stays the same when something takes `output`.
pub(crate) struct DecodedBlock { pub output: Vec<u8>, pub decoded_len: u64, pub encoded_len: usize, pub crc: u32, pub end_bit: u64 }

impl Decoder {
    /// Decode and check the block whose magic starts at `start_bit`.
    pub fn block(&mut self, data: &[u8], start_bit: u64, level: u8) -> Result<DecodedBlock> {
        let mut bits = Bits::at(data, start_bit)?;
        if bits.magic()? != BLOCK_MAGIC { return Err(decode_error(start_bit, DecodeError::InvalidMagic)); }
        let crc = bits.read(32)?;
        if bits.bit()? { return Err(decode_error(start_bit, DecodeError::RandomizedBlock)); }
        let origin = bits.read(24)? as usize;
        self.read_symbols(&mut bits, usize::from(level) * 100_000)?;
        if origin >= self.tt.len() { return Err(decode_error(start_bit, DecodeError::InvalidBlock)); }
        let output = self.unsort(origin);
        if bz2_crc32(&output) != crc { return Err(decode_error(start_bit, DecodeError::CrcMismatch)); }
        Ok(DecodedBlock { decoded_len: output.len() as u64, output, encoded_len: self.tt.len(), crc, end_bit: bits.position() })
    }

    /// Decode and check one block bounded by exact start/end markers, reusing working memory.
    pub(crate) fn decode_checked(&mut self, data: &[u8], start_bit: u64, end_bit: u64, level: u8, expected_crc: u32) -> Result<Vec<u8>> {
        if !(1..=9).contains(&level) { return Err(decode_error(start_bit, DecodeError::InvalidBlock)); }
        let block = self.block(data, start_bit, level)?;
        if block.crc != expected_crc || block.end_bit != end_bit { return Err(decode_error(block.end_bit, DecodeError::InvalidBlock)); }
        Ok(block.output)
    }

    /// Undo the Huffman, zero-run and move-to-front coding, leaving one byte of the sorted block in each `tt` entry.
    fn read_symbols(&mut self, bits: &mut Bits<'_>, block_size: usize) -> Result<()> {
        let mut recent = read_alphabet(bits)?;
        let end_symbol = recent.len() + 1;
        let table_count = bits.read(3)? as u8;
        if recent.is_empty() || !(2..=6).contains(&table_count) { return Err(decode_error(bits.position(), DecodeError::InvalidHuffman)); }
        let selectors = read_selectors(bits, table_count)?;
        let tables = (0..table_count).map(|_| read_table(bits, end_symbol + 1)).collect::<Result<Vec<_>>>()?;

        self.tt.clear();
        self.tt.reserve(block_size);
        let (mut run, mut unit) = (0, 1);
        for selector in selectors {
            let table = &tables[usize::from(selector)];
            for _ in 0..GROUP_SIZE {
                let symbol = table.decode(bits)?;
                if symbol <= 1 {
                    // Symbols 0 and 1 are the digits 1 and 2 of a base 2 run length, lowest first.
                    run += (symbol + 1) * unit;
                    unit *= 2;
                    if run > block_size { return Err(decode_error(bits.position(), DecodeError::BlockOverflow)); }
                    continue;
                }
                if run != 0 {
                    if self.tt.len() + run > block_size { return Err(decode_error(bits.position(), DecodeError::BlockOverflow)); }
                    self.tt.resize(self.tt.len() + run, u32::from(recent[0]));
                    (run, unit) = (0, 1);
                }
                if symbol == end_symbol { return Ok(()); }
                if self.tt.len() == block_size { return Err(decode_error(bits.position(), DecodeError::BlockOverflow)); }
                self.tt.push(u32::from(move_to_front(&mut recent, symbol - 1)));
            }
        }
        Err(decode_error(bits.position(), DecodeError::InvalidBlock))
    }

    /// Undo the Burrows-Wheeler transform and the first run-length coding.
    fn unsort(&mut self, origin: usize) -> Vec<u8> {
        // Where each byte's rows start in sorted order, then one past the last row linked so far.
        let mut starts = [0_u32; 257];
        for &byte in &self.tt { starts[byte as usize + 1] += 1; }
        for byte in 1..starts.len() { starts[byte] += starts[byte - 1]; }
        for index in 0..self.tt.len() {
            let start = &mut starts[self.tt[index] as u8 as usize];
            self.tt[*start as usize] |= (index as u32) << 8;
            *start += 1;
        }

        let mut output = Vec::with_capacity(self.tt.len());
        let mut position = self.tt[origin] >> 8;
        let (mut last, mut run) = (0, 0);
        for _ in 0..self.tt.len() {
            let entry = self.tt[position as usize];
            position = entry >> 8;
            let byte = entry as u8;
            if run == 4 {
                output.resize(output.len() + usize::from(byte), last);
                run = 0;
            } else {
                run = if byte == last { run + 1 } else { 1 };
                last = byte;
                output.push(byte);
            }
        }
        output
    }
}

/// The bytes used in a block. A 16-bit map says which of the 16 maps of 16 bytes follow it.
fn read_alphabet(bits: &mut Bits<'_>) -> Result<Vec<u8>> {
    let mut alphabet = Vec::new();
    let groups = bits.read(16)?;
    for group in (0..16).filter(|group| groups & (0x8000 >> group) != 0) {
        let values = bits.read(16)?;
        alphabet.extend((0..16).filter(|value| values & (0x8000 >> value) != 0).map(|value| group * 16 + value));
    }
    Ok(alphabet)
}

/// Which table decodes each group of symbols.
fn read_selectors(bits: &mut Bits<'_>, table_count: u8) -> Result<Vec<u8>> {
    let mut recent: Vec<_> = (0..table_count).collect();
    (0..bits.read(15)?).map(|_| {
        let mut index = 0;
        while bits.bit()? { index += 1; if index == recent.len() { return Err(decode_error(bits.position(), DecodeError::InvalidBlock)); } }
        Ok(move_to_front(&mut recent, index))
    }).collect()
}

fn read_table(bits: &mut Bits<'_>, symbols: usize) -> Result<Huffman> {
    let mut current = bits.read(5)?;
    let mut lengths = vec![0; symbols];
    for length in &mut lengths {
        loop {
            if !(1..=MAX_CODE_LEN as u32).contains(&current) { return Err(decode_error(bits.position(), DecodeError::InvalidHuffman)); }
            if !bits.bit()? { break; }
            if bits.bit()? { current -= 1; } else { current += 1; }
        }
        *length = current as u8;
    }
    Huffman::build(&lengths, bits.position())
}

#[inline]
pub(crate) fn move_to_front(values: &mut [u8], index: usize) -> u8 {
    let value = values[index];
    values.copy_within(..index, 1);
    values[0] = value;
    value
}

/// Decode and CRC-validate one bzip2 block bounded by two exact markers.
pub fn decode_block(data: &[u8], start_bit: u64, end_bit: u64, level: u8, expected_crc: u32) -> Result<Vec<u8>> {
    Decoder::default().decode_checked(data, start_bit, end_bit, level, expected_crc)
}

pub(crate) fn decode_error(bit_offset: u64, source: DecodeError) -> Error { Error::Decode { bit_offset, source } }
