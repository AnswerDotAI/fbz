use std::{io::Write, path::Path, thread};

use crate::{Error, MAX_DECODED_BLOCK, OutputSink, Result, WriterSink, cursor::Cursor, gzip, lz4};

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

    pub(crate) fn auto_threads(self, limit: usize) -> usize { if self.threads == 0 { self.resolved_threads().min(limit) } else { self.threads } }

    pub(crate) fn validate(self) -> Result<Self> {
        if self.memory_limit < MAX_DECODED_BLOCK {
            return Err(Error::InvalidConfiguration(format!("memory limit must be at least {MAX_DECODED_BLOCK} bytes")));
        }
        Ok(self)
    }
}

/// A byte-stream compression format accepted by the unified decoders.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum DecodeFormat {
    /// Detect the format from magic, falling back to the filename for path inputs.
    #[default] Auto,
    Bzip2,
    Gzip,
    Lz4,
}

impl DecodeFormat {
    fn explicit(self) -> Option<Format> {
        match self { Self::Auto => None, Self::Bzip2 => Some(Format::Bzip2), Self::Gzip => Some(Format::Gzip), Self::Lz4 => Some(Format::Lz4) }
    }

    pub(crate) fn detect_data(self, data: &[u8]) -> Result<Format> {
        self.explicit().or_else(|| Format::from_magic(data)).ok_or_else(|| {
            Error::UnsupportedFormat("cannot determine compression format; expected bzip2, gzip, or LZ4 magic, or an explicit DecodeFormat".into())
        })
    }

    pub fn detect_path(self, path: &Path, data: &[u8]) -> Result<Format> {
        match self.explicit() { Some(format) => Ok(format), None => Format::detect(path, data) }
    }
}

/// A compression or archive format recognized by fbz.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Format { Bzip2, Gzip, Lz4, Zip }

impl Format {
    /// Detect a format from stream magic, falling back to the path extension.
    pub fn detect(path: impl AsRef<Path>, data: &[u8]) -> Result<Self> {
        if let Some(format) = Self::from_magic(data) { return Ok(format); }
        if let Some(format) = Self::from_path(path.as_ref()) { return Ok(format); }
        Err(Error::UnsupportedFormat(format!(
            "cannot determine compression format for {}; expected a bzip2, gzip, LZ4, or ZIP extension or magic", path.as_ref().display()
        )))
    }

    /// Infer a format from a recognized filename extension.
    pub fn from_path(path: &Path) -> Option<Self> {
        match path.extension()?.to_str()?.to_ascii_lowercase().as_str() {
            "bz2" | "bzip2" | "tbz" | "tbz2" => Some(Self::Bzip2), "gz" | "gzip" | "tgz" => Some(Self::Gzip), "lz4" => Some(Self::Lz4),
            "zip" => Some(Self::Zip), _ => None
        }
    }

    /// Infer a format from its leading magic bytes.
    pub fn from_magic(data: &[u8]) -> Option<Self> {
        if data.starts_with(b"BZh") { return Some(Self::Bzip2); }
        if data.starts_with(&[0x1f, 0x8b]) { return Some(Self::Gzip); }
        if [b"PK\x03\x04", b"PK\x05\x06", b"PK\x07\x08"].iter().any(|magic| data.starts_with(*magic)) { return Some(Self::Zip); }
        let magic = Cursor { data, position: 0 }.u32()?;
        (magic == lz4::FRAME_MAGIC || lz4::SKIPPABLE_MAGIC.contains(&magic)).then_some(Self::Lz4)
    }
}

/// Decode a single-stream format through the shared owned-chunk output path.
#[doc(hidden)]
pub fn decode_stream_to_sink_with_progress(
    format: Format, data: &[u8], output: &mut impl OutputSink, options: DecodeOptions, progress: impl FnMut(DecodeProgress)) -> Result<()> {
    match format {
        Format::Bzip2 => crate::decode::decompress_to_sink_with_progress(data, output, options, progress),
        Format::Gzip => gzip::decompress_to_sink_with_progress(data, output, options, progress).map(drop),
        Format::Lz4 => lz4::decompress_to_sink_with_progress(data, output, options, progress).map(drop),
        Format::Zip => Err(Error::UnsupportedFormat("ZIP archives do not have one decoded byte stream".into())),
    }
}

/// Decode bzip2, gzip, or LZ4 bytes selected by magic or `options.format`.
pub fn decompress(data: &[u8], options: DecodeOptions) -> Result<Vec<u8>> {
    let mut output = Vec::new();
    decompress_to_writer(data, &mut output, options)?;
    Ok(output)
}

/// Decode bzip2, gzip, or LZ4 bytes to a streaming output.
pub fn decompress_to_writer(data: &[u8], output: &mut impl Write, options: DecodeOptions) -> Result<()> {
    decompress_to_writer_with_progress(data, output, options, |_| {})
}

/// Decode a byte stream and report completed compressed and decoded bytes.
pub fn decompress_to_writer_with_progress(data: &[u8], output: &mut impl Write, options: DecodeOptions, progress: impl FnMut(DecodeProgress)) -> Result<()> {
    let format = options.format.detect_data(data)?;
    let mut output = WriterSink::new(output);
    decode_stream_to_sink_with_progress(format, data, &mut output, options, progress)
}
