//! Gzip framing (RFC 1952) over the in-repo raw DEFLATE codecs.

#[cfg(feature = "serde")] use serde::{Serialize, Serializer};
use std::io::{self, Write};

use crate::{
    DecodeOptions, DecodeProgress, EncodeOptions, Error, OutputSink, Result, WriterSink, cursor::Cursor,
    deflate_decode::{DeflateStream, OUTPUT_CHUNK, decompress_stream}, deflate_encode
};

pub use crate::deflate_decode::{Block, BlockKind, DeflateReport};

/// Serialize header text, which gzip doesn't promise is UTF-8.
#[cfg(feature = "serde")]
fn lossy<S: Serializer>(text: &Option<Vec<u8>>, serializer: S) -> std::result::Result<S::Ok, S::Error> {
    text.as_deref().map(String::from_utf8_lossy).serialize(serializer)
}

#[derive(Clone, Debug, PartialEq, Eq)]
#[cfg_attr(feature = "serde", derive(Serialize))]
pub struct Member {
    pub compressed_start: u64, pub deflate_start: u64, pub compressed_end: u64, pub decoded_start: u64,
    #[cfg_attr(feature = "serde", serde(rename = "decoded_bytes"))] pub decoded_len: u64, pub expected_crc: u32, pub mtime: u32, pub extra_flags: u8,
    pub operating_system: u8, #[cfg_attr(feature = "serde", serde(serialize_with = "lossy"))] pub name: Option<Vec<u8>>,
    #[cfg_attr(feature = "serde", serde(serialize_with = "lossy"))] pub comment: Option<Vec<u8>>
}

#[derive(Clone, Debug, PartialEq, Eq)]
#[cfg_attr(feature = "serde", derive(Serialize))]
pub struct Report {
    #[cfg_attr(feature = "serde", serde(rename = "source_bytes"))] pub source_len: u64,
    #[cfg_attr(feature = "serde", serde(rename = "decoded_bytes"))] pub decoded_len: u64, pub members: Vec<Member>, pub blocks: Vec<Block>,
    pub speculative_chunks: u64, pub fallback_chunks: u64
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct EncodeReport { pub input_len: u64, pub output_len: u64, pub crc: u32 }

pub struct Encoder<W: Write> { inner: deflate_encode::Encoder<W> }

impl<W: Write> Encoder<W> {
    pub fn new(mut output: W, options: EncodeOptions) -> Result<Self> {
        let options = deflate_encode::validate_options(options)?;
        let extra_flags = match options.level_or(6) { 1..=2 => 4, 8..=9 => 2, _ => 0 };
        output.write_all(&[0x1f, 0x8b, 8, 0, 0, 0, 0, 0, extra_flags, 255])?;
        Ok(Self { inner: deflate_encode::Encoder::new(output, options)? })
    }

    pub fn finish(self) -> Result<(W, EncodeReport)> {
        let (mut output, deflate) = self.inner.finish()?;
        output.write_all(&deflate.crc.to_le_bytes())?;
        output.write_all(&(deflate.input_len as u32).to_le_bytes())?;
        output.flush()?;
        Ok((output, EncodeReport { input_len: deflate.input_len, output_len: deflate.output_len + 18, crc: deflate.crc }))
    }
}

impl<W: Write> Write for Encoder<W> {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> { self.inner.write(bytes) }

    fn flush(&mut self) -> io::Result<()> { self.inner.flush() }
}

#[derive(Clone, Debug)]
struct Header { deflate_start: usize, mtime: u32, extra_flags: u8, operating_system: u8, name: Option<Vec<u8>>, comment: Option<Vec<u8>> }

pub fn decompress(data: &[u8], options: DecodeOptions) -> Result<Vec<u8>> {
    let mut output = Vec::new();
    if data.len() >= OUTPUT_CHUNK { output.reserve_exact(data.len()); }
    decompress_to_writer(data, &mut output, options)?;
    Ok(output)
}

pub fn decompress_to_writer(data: &[u8], output: &mut impl Write, options: DecodeOptions) -> Result<Report> {
    decompress_to_writer_with_progress(data, output, options, |_| {})
}

pub fn decompress_to_writer_with_progress(
    data: &[u8], output: &mut impl Write, options: DecodeOptions, progress: impl FnMut(DecodeProgress)) -> Result<Report> {
    let mut output = WriterSink::new(output);
    decompress_to_sink_with_progress(data, &mut output, options, progress)
}

/// Decode into an output that can take ownership of completed chunks.
pub(crate) fn decompress_to_sink_with_progress(
    data: &[u8], output: &mut impl OutputSink, options: DecodeOptions, mut progress: impl FnMut(DecodeProgress)) -> Result<Report> {
    let options = options.validate()?;
    let mut members = Vec::new();
    let mut blocks = Vec::new();
    let mut position = 0_usize;
    let mut decoded_total = 0_u64;
    let mut speculative_total = 0_u64;
    let mut fallback_total = 0_u64;

    while position < data.len() {
        if !members.is_empty() && data[position..].iter().all(|&byte| byte == 0) { break; }
        let member_start = position;
        let header = parse_header(data, position)?;
        let member_number = u32::try_from(members.len()).map_err(|_| invalid("too many gzip members"))?;
        let stream = DeflateStream { start_byte: header.deflate_start, end_byte: data.len(), member: member_number, decoded_base: decoded_total };
        let decoded = decompress_stream(data, stream, output, options, &mut progress)?;
        let trailer = (decoded.compressed_end_bit as usize).div_ceil(8);
        let mut input = Cursor { data, position: trailer };
        let (Some(expected_crc), Some(expected_size)) = (input.u32(), input.u32()) else { return Err(invalid_at(trailer, "truncated member trailer")); };
        if decoded.crc != expected_crc {
            return Err(invalid_at(trailer, format!("CRC32 mismatch: expected {expected_crc:08x}, decoded {:08x}", decoded.crc)));
        }
        if decoded.decoded_len as u32 != expected_size {
            return Err(invalid_at(trailer + 4, format!("ISIZE mismatch: expected {expected_size}, decoded {}", decoded.decoded_len as u32)));
        }
        decoded_total = decoded_total.checked_add(decoded.decoded_len).ok_or_else(|| invalid("decoded offset overflow"))?;
        speculative_total += decoded.speculative_chunks;
        fallback_total += decoded.fallback_chunks;
        blocks.extend(decoded.blocks);
        position = input.position;
        members.push(Member { compressed_start: member_start as u64, deflate_start: header.deflate_start as u64, compressed_end: position as u64,
            decoded_start: decoded_total - decoded.decoded_len, decoded_len: decoded.decoded_len, expected_crc, mtime: header.mtime,
            extra_flags: header.extra_flags, operating_system: header.operating_system, name: header.name, comment: header.comment });
        progress(DecodeProgress { compressed_bytes: position as u64, decoded_bytes: decoded_total });
    }
    if members.is_empty() { return Err(invalid("input contains no gzip members")); }
    output.flush()?;
    progress(DecodeProgress { compressed_bytes: data.len() as u64, decoded_bytes: decoded_total });
    Ok(Report { source_len: data.len() as u64, decoded_len: decoded_total, members, blocks, speculative_chunks: speculative_total,
        fallback_chunks: fallback_total })
}

fn parse_header(data: &[u8], start: usize) -> Result<Header> {
    let mut input = Cursor { data, position: start };
    let fixed: [u8; 10] = input.array().ok_or_else(|| invalid_at(start, "truncated member header"))?;
    let [id1, id2, method, flags, .., extra_flags, operating_system] = fixed;
    if [id1, id2] != [0x1f, 0x8b] { return Err(invalid_at(start, "missing 1f 8b magic")); }
    if method != 8 { return Err(invalid_at(start + 2, format!("unsupported compression method {method}"))); }
    if flags & 0xe0 != 0 { return Err(invalid_at(start + 3, format!("reserved header flags set: {flags:02x}"))); }
    let mtime = u32::from_le_bytes(fixed[4..8].try_into().unwrap());
    if flags & 0x04 != 0 {
        let length = input.u16().ok_or_else(|| invalid_at(input.position, "truncated FEXTRA length"))?;
        input.bytes(length.into()).ok_or_else(|| invalid_at(input.position, "truncated FEXTRA data"))?;
    }
    let name = if flags & 0x08 != 0 { Some(read_zero_terminated(&mut input, "FNAME")?) } else { None };
    let comment = if flags & 0x10 != 0 { Some(read_zero_terminated(&mut input, "FCOMMENT")?) } else { None };
    if flags & 0x02 != 0 {
        let end = input.position;
        let expected = input.u16().ok_or_else(|| invalid_at(end, "truncated FHCRC"))?;
        let actual = crc32(&data[start..end]) as u16;
        if actual != expected { return Err(invalid_at(end, format!("header CRC16 mismatch: expected {expected:04x}, decoded {actual:04x}"))); }
    }
    Ok(Header { deflate_start: input.position, mtime, extra_flags, operating_system, name, comment })
}

fn read_zero_terminated(input: &mut Cursor<'_>, field: &str) -> Result<Vec<u8>> {
    let length = input.rest().iter().position(|&byte| byte == 0).ok_or_else(|| invalid_at(input.position, format!("unterminated {field}")))?;
    let value = input.rest()[..length].to_vec();
    input.position += length + 1;
    Ok(value)
}

pub fn crc32(data: &[u8]) -> u32 { crc32fast::hash(data) }

fn invalid(message: impl Into<String>) -> Error { Error::InvalidGzip(message.into()) }

fn invalid_at(byte: usize, message: impl Into<String>) -> Error { invalid(format!("at byte {byte}: {}", message.into())) }
