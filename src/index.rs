#[cfg(feature = "serde")] use serde::{Serialize, Serializer};
use std::{fs, path::Path};

use crate::{BlockIndex, Bzip2Report, Error, Result, StreamIndex, cursor::Cursor};

const MAGIC: &[u8; 8] = b"FBZ2IDX\0";
const VERSION: u32 = 2;
const CHECKSUM_LEN: usize = 32;
const HEADER_WIRE_LEN: usize = 8 + 4 + 8 + 32 + 8 + 8;
const STREAM_WIRE_LEN: usize = 8 + 1 + 8 + 8 + 4;
const BLOCK_WIRE_LEN: usize = 8 + 8 + 8 + 4;

#[cfg(feature = "serde")]
fn hex<S: Serializer>(hash: &[u8; 32], serializer: S) -> std::result::Result<S::Ok, S::Error> { serializer.collect_str(&blake3::Hash::from(*hash)) }

#[derive(Clone, Debug, PartialEq, Eq)]
#[cfg_attr(feature = "serde", derive(Serialize))]
pub struct Index {
    #[cfg_attr(feature = "serde", serde(rename = "source_bytes"))] pub source_len: u64,
    #[cfg_attr(feature = "serde", serde(serialize_with = "hex"))] pub source_hash: [u8; 32],
    #[cfg_attr(feature = "serde", serde(rename = "decoded_bytes"))] pub decoded_len: u64, pub streams: Vec<StreamIndex>, pub blocks: Vec<BlockIndex>
}

impl Index {
    pub(crate) fn from_report(source: &[u8], report: Bzip2Report) -> Self {
        Self { source_len: report.source_len, source_hash: *blake3::hash(source).as_bytes(), decoded_len: report.decoded_len, streams: report.streams,
            blocks: report.blocks }
    }

    pub fn to_bytes(&self) -> Vec<u8> {
        let mut out = Vec::with_capacity(HEADER_WIRE_LEN + self.streams.len() * STREAM_WIRE_LEN + self.blocks.len() * BLOCK_WIRE_LEN + CHECKSUM_LEN);
        out.extend_from_slice(MAGIC);
        out.extend_from_slice(&VERSION.to_le_bytes());
        out.extend_from_slice(&self.source_len.to_le_bytes());
        out.extend_from_slice(&self.source_hash);
        for value in [self.streams.len() as u64, self.blocks.len() as u64] { out.extend_from_slice(&value.to_le_bytes()); }
        for s in &self.streams {
            out.extend_from_slice(&s.compressed_header_byte.to_le_bytes());
            out.push(s.block_size_100k);
            for value in [s.block_count, s.eos_bit] { out.extend_from_slice(&value.to_le_bytes()); }
            out.extend_from_slice(&s.expected_stream_crc.to_le_bytes());
        }
        for b in &self.blocks {
            for value in [b.compressed_start_bit, b.compressed_end_bit, b.decoded_len] { out.extend_from_slice(&value.to_le_bytes()); }
            out.extend_from_slice(&b.expected_crc.to_le_bytes());
        }
        out.extend_from_slice(blake3::hash(&out).as_bytes());
        out
    }

    pub fn from_bytes(encoded: &[u8], source: &[u8]) -> Result<Self> {
        if encoded.len() < CHECKSUM_LEN { return Err(invalid("truncated header")); }
        let (payload, checksum) = encoded.split_at(encoded.len() - CHECKSUM_LEN);
        if blake3::hash(payload).as_bytes() != checksum { return Err(invalid("payload checksum mismatch")); }
        let mut input = Cursor { data: payload, position: 0 };
        let truncated = || invalid("truncated payload");
        let count = |value: u64, name| usize::try_from(value).map_err(|_| invalid(format!("{name} does not fit this platform")));
        if input.bytes(8).ok_or_else(truncated)? != MAGIC { return Err(invalid("bad magic")); }
        if input.u32().ok_or_else(truncated)? != VERSION { return Err(invalid("unsupported version")); }
        let (source_len, source_hash, stream_count, block_count) =
            (|| Some((input.u64()?, input.array()?, input.u64()?, input.u64()?)))().ok_or_else(truncated)?;
        let (stream_count, block_count) = (count(stream_count, "stream count")?, count(block_count, "block count")?);
        if source_len != source.len() as u64 { return Err(invalid("source identity mismatch")); }
        let stream_bytes = stream_count.checked_mul(STREAM_WIRE_LEN).ok_or_else(|| invalid("record counts overflow"))?;
        let required = block_count.checked_mul(BLOCK_WIRE_LEN).and_then(|b| stream_bytes.checked_add(b)).ok_or_else(|| invalid("record counts overflow"))?;
        if input.rest().len() != required { return Err(invalid("record counts do not match payload length")); }
        if source_hash != *blake3::hash(source).as_bytes() { return Err(invalid("source identity mismatch")); }

        let (s_bytes, b_bytes) = input.rest().split_at(stream_bytes);
        let (mut s_in, mut b_in) = (Cursor { data: s_bytes, position: 0 }, Cursor { data: b_bytes, position: 0 });
        let (mut streams, mut blocks, mut decoded) = (Vec::with_capacity(stream_count), Vec::with_capacity(block_count), 0_u64);
        for stream_idx in 0..stream_count {
            let (header_byte, level, block_count_s, eos_bit, crc) =
                (s_in.u64().unwrap(), s_in.u8().unwrap(), s_in.u64().unwrap(), s_in.u64().unwrap(), s_in.u32().unwrap());
            let (first_block, decoded_start) = (blocks.len() as u64, decoded);
            if first_block.checked_add(block_count_s).is_none_or(|end| end > block_count as u64) { return Err(invalid("stream block range is out of bounds")); }
            for _ in 0..block_count_s {
                let (start_bit, end_bit, decoded_len, expected_crc) = (b_in.u64().unwrap(), b_in.u64().unwrap(), b_in.u64().unwrap(), b_in.u32().unwrap());
                blocks.push(BlockIndex { compressed_start_bit: start_bit, compressed_end_bit: end_bit, decoded_start: decoded, decoded_len, expected_crc,
                    stream: stream_idx as u64 });
                decoded = decoded.checked_add(decoded_len).ok_or_else(|| invalid("decoded offset overflow"))?;
            }
            streams.push(StreamIndex { compressed_header_byte: header_byte, block_size_100k: level, first_block, block_count: block_count_s, decoded_start,
                decoded_len: decoded - decoded_start, eos_bit, expected_stream_crc: crc });
        }
        if !b_in.rest().is_empty() { return Err(invalid("stream records do not cover all blocks")); }
        let index = Self { source_len, source_hash, decoded_len: decoded, streams, blocks };
        index.validate()?;
        Ok(index)
    }

    pub fn save(&self, path: impl AsRef<Path>) -> Result<()> { fs::write(path, self.to_bytes()).map_err(Error::from) }

    pub fn load(path: impl AsRef<Path>, source: &[u8]) -> Result<Self> { Self::from_bytes(&fs::read(path)?, source) }

    pub(crate) fn validate(&self) -> Result<()> {
        let source_bits = self.source_len.checked_mul(8).ok_or_else(|| invalid("source length overflow"))?;
        let (mut decoded, mut first_block, mut prev_end_bit) = (0_u64, 0_u64, 0_u64);
        for (number, stream) in self.streams.iter().enumerate() {
            if !(1..=9).contains(&stream.block_size_100k) || stream.compressed_header_byte > self.source_len || stream.first_block != first_block
                || stream.decoded_start != decoded || stream.eos_bit > source_bits { return Err(invalid("stream record is inconsistent")); }
            let end = first_block.checked_add(stream.block_count).filter(|&end| end <= self.blocks.len() as u64)
                .ok_or_else(|| invalid("stream block range is out of bounds"))?;
            for block in &self.blocks[first_block as usize..end as usize] {
                if block.decoded_start != decoded || block.decoded_len == 0 { return Err(invalid("block decoded offsets are not contiguous")); }
                if block.compressed_start_bit >= block.compressed_end_bit || block.compressed_end_bit > source_bits {
                    return Err(invalid("block compressed range is invalid"));
                }
                if block.compressed_start_bit < prev_end_bit { return Err(invalid("block compressed ranges overlap or are out of order")); }
                if block.stream != number as u64 { return Err(invalid("block belongs to the wrong stream")); }
                decoded = decoded.checked_add(block.decoded_len).ok_or_else(|| invalid("decoded offset overflow"))?;
                prev_end_bit = block.compressed_end_bit;
            }
            if decoded - stream.decoded_start != stream.decoded_len { return Err(invalid("stream decoded size does not match its blocks")); }
            first_block = end;
        }
        if first_block != self.blocks.len() as u64 || decoded != self.decoded_len { return Err(invalid("stream records do not cover decoded data")); }
        Ok(())
    }
}

fn invalid(message: impl Into<String>) -> Error { Error::InvalidIndex(message.into()) }
