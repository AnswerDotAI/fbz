//! ZIP archive creation using fbz's raw-DEFLATE encoder.

use fs::{File, Metadata};
use std::path::Component;
use std::{fs, io::{self, Write}, path::{Path, PathBuf}, time::UNIX_EPOCH};

use crate::{EncodeOptions, Error, Result, deflate_encode, pipeline::{Job, PipelineLimits, Workers, run_ordered}};

const UTF8_NAME: u16 = 0x0800;
const DATA_DESCRIPTOR: u16 = 0x0008;
const METHOD_STORED: u16 = 0;
const METHOD_DEFLATE: u16 = 8;
const MADE_BY: u16 = (3 << 8) | 45; // Unix, specification 4.5
const ZIP32_LIMIT: u64 = u32::MAX as u64;
const SMALL_WORKING_MEMORY: usize = 8 * 1024 * 1024;
const SINGLE_ENTRY_PARALLEL: u64 = 16 * 1024 * 1024;
const MULTI_ENTRY_PARALLEL: u64 = 64 * 1024 * 1024;

/// One archive entry. Directories are stored without recursively adding their contents.
#[derive(Clone, Debug)]
pub struct PathInput { pub source: PathBuf, pub archive_path: PathBuf }

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Kind { File, Directory, Symlink }

struct Entry { source: PathBuf, name: String, kind: Kind, size: u64, mode: u32, modified: Option<u32> }

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct EncodeReport { pub entries: usize, pub input_len: u64, pub output_len: u64 }

/// Controls how [`archive_dir`] walks a directory tree.
#[derive(Clone, Copy, Debug)]
pub struct DirOptions {
    pub encode: EncodeOptions,
    /// Store symbolic links as ZIP symlink entries; when false, symlinks are skipped.
    pub symlinks: bool,
    /// Skip unreadable descendant entries and unsupported special files; root errors still fail.
    pub skip_unreadable: bool,
}

impl Default for DirOptions { fn default() -> Self { Self { encode: EncodeOptions::default(), symlinks: true, skip_unreadable: false } } }

fn invalid(message: impl Into<String>) -> Error { Error::InvalidZip(message.into()) }

#[cfg(unix)]
fn mode(metadata: &Metadata) -> u32 { std::os::unix::fs::MetadataExt::mode(metadata) }

#[cfg(not(unix))]
fn mode(metadata: &Metadata) -> u32 { if metadata.is_dir() { 0o040755 } else { 0o100644 } }

fn modified(metadata: &Metadata) -> Option<u32> { metadata.modified().ok()?.duration_since(UNIX_EPOCH).ok()?.as_secs().try_into().ok() }

#[cfg(unix)]
fn symlink_bytes(path: &Path) -> Result<Vec<u8>> { use std::os::unix::ffi::OsStrExt; Ok(fs::read_link(path)?.as_os_str().as_bytes().to_vec()) }

#[cfg(not(unix))]
fn symlink_bytes(path: &Path) -> Result<Vec<u8>> { Ok(fs::read_link(path)?.as_os_str().to_string_lossy().into_owned().into_bytes()) }

fn zip_name(path: &Path, directory: bool) -> Result<String> {
    let mut parts = Vec::new();
    for component in path.components() {
        match component {
            Component::Normal(part) => parts.push(part.to_str().ok_or_else(|| invalid(format!("ZIP path {} is not UTF-8", path.display())))?),
            Component::CurDir => {} _ => return Err(invalid(format!("unsafe ZIP path {}", path.display())))
        }
    }
    if parts.is_empty() { return Err(invalid("empty ZIP path")); }
    let mut name = parts.join("/");
    if directory { name.push('/'); }
    Ok(name)
}

fn entry(input: &PathInput) -> Result<Entry> {
    let PathInput { source, archive_path } = input;
    let metadata = fs::symlink_metadata(source)?;
    let kind = if metadata.file_type().is_symlink() { Kind::Symlink }
    else if metadata.is_dir() { Kind::Directory }
    else if metadata.is_file() { Kind::File }
    else { return Err(invalid(format!("unsupported filesystem entry {}", source.display()))); };
    let size = match kind { Kind::File => metadata.len(), Kind::Symlink => symlink_bytes(source)?.len() as u64, Kind::Directory => 0 };
    Ok(Entry { source: source.to_path_buf(), name: zip_name(archive_path, kind == Kind::Directory)?, kind, size, mode: mode(&metadata),
        modified: modified(&metadata) })
}

struct CountingWriter<W> { inner: W, position: u64 }

impl<W: Write> Write for CountingWriter<W> {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        let written = self.inner.write(bytes)?;
        self.position += written as u64;
        Ok(written)
    }

    fn flush(&mut self) -> io::Result<()> { self.inner.flush() }
}

/// Header values for an encoded entry. The CRC and sizes of a `streamed` entry stay zero until its data has been written.
struct Record<'a> { entry: &'a Entry, method: u16, crc: u32, compressed: u64, uncompressed: u64, offset: u64, zip64: bool, streamed: bool }

impl Record<'_> {
    /// Append the fields common to both headers and return the extra field that follows the name. Zip64 moves `values` there.
    fn push_fields(&self, out: &mut Vec<u8>, zip64: bool, values: &[u64]) -> Result<Vec<u8>> {
        let mut extra = Vec::new();
        if zip64 {
            extra.extend(1_u16.to_le_bytes());
            extra.extend((values.len() as u16 * 8).to_le_bytes());
            extra.extend(values.iter().flat_map(|value| value.to_le_bytes()));
        }
        if let Some(modified) = self.entry.modified {
            extra.extend([0x55, 0x54, 5, 0, 1]);
            extra.extend(modified.to_le_bytes());
        }
        let size = |value: u64| if zip64 { u32::MAX } else { value as u32 }.to_le_bytes();
        let name_len = u16::try_from(self.entry.name.len()).map_err(|_| invalid("ZIP path exceeds 65535 bytes"))?;
        out.extend(if zip64 { 45_u16 } else { 20 }.to_le_bytes());
        out.extend(if self.streamed { UTF8_NAME | DATA_DESCRIPTOR } else { UTF8_NAME }.to_le_bytes());
        out.extend(self.method.to_le_bytes());
        out.extend([0; 4]); // DOS time and date
        out.extend(self.crc.to_le_bytes());
        out.extend(size(self.compressed));
        out.extend(size(self.uncompressed));
        out.extend(name_len.to_le_bytes());
        out.extend((extra.len() as u16).to_le_bytes());
        Ok(extra)
    }

    fn local_header(&self) -> Result<Vec<u8>> {
        let mut out = 0x0403_4b50_u32.to_le_bytes().to_vec();
        let extra = self.push_fields(&mut out, self.zip64, &[self.uncompressed, self.compressed])?;
        out.extend(self.entry.name.as_bytes());
        out.extend(extra);
        Ok(out)
    }

    fn descriptor(&self) -> Result<Vec<u8>> {
        let mut out = 0x0807_4b50_u32.to_le_bytes().to_vec();
        out.extend(self.crc.to_le_bytes());
        for size in [self.compressed, self.uncompressed] {
            if self.zip64 { out.extend(size.to_le_bytes()); }
            else if size < ZIP32_LIMIT { out.extend((size as u32).to_le_bytes()); }
            else { return Err(invalid(format!("{} grew past 4 GiB during compression", self.entry.name))); }
        }
        Ok(out)
    }

    fn central_header(&self) -> Result<Vec<u8>> {
        let zip64 = self.zip64 || self.offset >= ZIP32_LIMIT;
        let mut out = 0x0201_4b50_u32.to_le_bytes().to_vec();
        out.extend(MADE_BY.to_le_bytes());
        let extra = self.push_fields(&mut out, zip64, &[self.uncompressed, self.compressed, self.offset])?;
        out.extend([0; 6]); // Comment length, disk number and internal attributes
        out.extend((self.entry.mode << 16).to_le_bytes());
        out.extend(if zip64 { u32::MAX } else { self.offset as u32 }.to_le_bytes());
        out.extend(self.entry.name.as_bytes());
        out.extend(extra);
        Ok(out)
    }
}

fn may_need_zip64(size: u64) -> bool { size >= 0xff00_0000 }

fn prepare(entry: &Entry, options: EncodeOptions) -> Result<(Record<'_>, Vec<u8>)> {
    let plain = match entry.kind { Kind::Directory => Vec::new(), Kind::Symlink => symlink_bytes(&entry.source)?, Kind::File => fs::read(&entry.source)? };
    let uncompressed = plain.len() as u64;
    let (method, crc, bytes) = if entry.kind == Kind::File {
        let mut encoded = Vec::with_capacity(plain.len() / 2);
        let mut encoder = deflate_encode::Encoder::new(&mut encoded, EncodeOptions { threads: 1, ..options })?;
        encoder.write_all(&plain)?;
        let (_, report) = encoder.finish()?;
        if encoded.len() < plain.len() { (METHOD_DEFLATE, report.crc, encoded) } else { (METHOD_STORED, report.crc, plain) }
    } else { (METHOD_STORED, crc32fast::hash(&plain), plain) };
    let zip64 = may_need_zip64(uncompressed);
    Ok((Record { entry, method, crc, compressed: bytes.len() as u64, uncompressed, offset: 0, zip64, streamed: false }, bytes))
}

fn write_prepared<'a, W: Write>(output: &mut CountingWriter<W>, (mut record, bytes): (Record<'a>, Vec<u8>)) -> Result<Record<'a>> {
    record.offset = output.position;
    output.write_all(&record.local_header()?)?;
    output.write_all(&bytes)?;
    Ok(record)
}

fn write_streamed<'a, W: Write>(output: &mut CountingWriter<W>, entry: &'a Entry, options: EncodeOptions) -> Result<Record<'a>> {
    let mut file = File::open(&entry.source)?;
    let mut record = Record { entry, method: METHOD_DEFLATE, crc: 0, compressed: 0, uncompressed: 0, offset: output.position, zip64: may_need_zip64(entry.size),
        streamed: true };
    output.write_all(&record.local_header()?)?;
    let mut encoder = deflate_encode::Encoder::new(&mut *output, options)?;
    io::copy(&mut file, &mut encoder)?;
    let (_, report) = encoder.finish()?;
    (record.crc, record.compressed, record.uncompressed) = (report.crc, report.output_len, report.input_len);
    output.write_all(&record.descriptor()?)?;
    Ok(record)
}

fn finish_archive<W: Write>(output: &mut CountingWriter<W>, records: &[Record<'_>]) -> Result<()> {
    let start = output.position;
    for record in records { output.write_all(&record.central_header()?)?; }
    let end = output.position;
    let (count, size) = (records.len() as u64, end - start);
    let mut out = Vec::new();
    if records.iter().any(|record| record.zip64) || count >= u16::MAX as u64 || start >= ZIP32_LIMIT || size >= ZIP32_LIMIT {
        out.extend(0x0606_4b50_u32.to_le_bytes());
        out.extend(44_u64.to_le_bytes());
        out.extend(MADE_BY.to_le_bytes());
        out.extend(45_u16.to_le_bytes());
        out.extend([0; 8]); // Disk numbers
        for value in [count, count, size, start] { out.extend(value.to_le_bytes()); }
        out.extend(0x0706_4b50_u32.to_le_bytes());
        out.extend([0; 4]); // Disk number
        out.extend(end.to_le_bytes());
        out.extend(1_u32.to_le_bytes());
    }
    out.extend(0x0605_4b50_u32.to_le_bytes());
    out.extend([0; 4]); // Disk numbers
    for _ in 0..2 { out.extend((count.min(u16::MAX as u64) as u16).to_le_bytes()); }
    for value in [size, start] { out.extend((value.min(ZIP32_LIMIT) as u32).to_le_bytes()); }
    out.extend([0; 2]); // Comment length
    output.write_all(&out)?;
    output.flush()?;
    Ok(())
}

/// Write exactly the supplied entries; directory contents must be listed explicitly.
pub fn create_to_writer<W: Write + ?Sized>(inputs: &[PathInput], output: &mut W, options: EncodeOptions) -> Result<EncodeReport> {
    let options = options.validate()?;
    let mut entries = inputs.iter().map(entry).collect::<Result<Vec<_>>>()?;
    entries.sort_unstable_by(|left, right| left.name.cmp(&right.name));
    for pair in entries.windows(2) { if pair[0].name == pair[1].name { return Err(invalid(format!("duplicate ZIP path {}", pair[0].name))); } }
    let (files, other): (Vec<_>, Vec<_>) = entries.iter().partition(|entry| entry.kind == Kind::File);
    if !files.is_empty() { deflate_encode::validate_options(options)?; }
    let threshold = if files.len() == 1 { SINGLE_ENTRY_PARALLEL } else { MULTI_ENTRY_PARALLEL };
    let small_reservation = |entry: &Entry| (entry.size as usize).saturating_mul(2).saturating_add(SMALL_WORKING_MEMORY);
    let (large, small): (Vec<_>, Vec<_>) = files.into_iter().partition(|entry| entry.size >= threshold || small_reservation(entry) > options.memory_limit);

    let mut output = CountingWriter { inner: output, position: 0 };
    let mut records = Vec::with_capacity(entries.len());
    for entry in other { records.push(write_prepared(&mut output, prepare(entry, options)?)?); }
    for entry in large { records.push(write_streamed(&mut output, entry, options)?); }
    if options.resolved_threads() == 1 || small.len() <= 1 {
        for entry in small { records.push(write_prepared(&mut output, prepare(entry, options)?)?); }
    } else {
        let jobs: Vec<_> = small.into_iter().enumerate().map(|(key, entry)| Job { key, reservation: small_reservation(entry), payload: entry }).collect();
        let workers = options.resolved_threads().min(jobs.len());
        run_ordered(
            Workers::Count(workers), &jobs, PipelineLimits { memory: options.memory_limit, active: workers.saturating_mul(4) },
            |_: &mut (), entry| prepare(entry, options), |result| result.as_ref().map_or(0, |(_, bytes)| bytes.capacity()), |results| {
                for key in 0..jobs.len() { records.push(write_prepared(&mut output, results.take(key)??)?); }
                Ok(())
            })?;
    }
    finish_archive(&mut output, &records)?;
    let input_len = records.iter().map(|record| record.uncompressed).sum();
    Ok(EncodeReport { entries: records.len(), input_len, output_len: output.position })
}

fn allow_denied<T>(res: io::Result<T>, skip: bool) -> io::Result<Option<T>> {
    match res { Ok(v) => Ok(Some(v)), Err(e) if skip && e.kind() == io::ErrorKind::PermissionDenied => Ok(None), Err(e) => Err(e) }
}

fn dir_root_name(folder: &Path) -> Result<PathBuf> {
    folder.file_name().map(PathBuf::from).or_else(|| fs::canonicalize(folder).ok()?.file_name().map(PathBuf::from))
        .ok_or_else(|| invalid(format!("cannot derive archive root for {}", folder.display())))
}

fn walk_dir(dir: &Path, archive_dir: &Path, is_root: bool, options: DirOptions, out: &mut Vec<PathInput>) -> Result<()> {
    let Some(entries) = allow_denied(fs::read_dir(dir), !is_root && options.skip_unreadable)? else { return Ok(()) };
    out.push(PathInput { source: dir.to_path_buf(), archive_path: archive_dir.to_path_buf() });
    for entry in entries {
        let Some(entry) = allow_denied(entry, options.skip_unreadable)? else { continue };
        let (path, archive_path) = (entry.path(), archive_dir.join(entry.file_name()));
        let Some(meta) = allow_denied(fs::symlink_metadata(&path), options.skip_unreadable)? else { continue };
        let kind = meta.file_type();
        if kind.is_dir() { walk_dir(&path, &archive_path, false, options, out)?; continue; }
        let keep = if kind.is_file() { !options.skip_unreadable || allow_denied(File::open(&path), true)?.is_some() }
        else if kind.is_symlink() {
            options.symlinks && (!options.skip_unreadable || allow_denied(fs::read_link(&path), true)?.is_some())
        } else if options.skip_unreadable { false }
        else { return Err(invalid(format!("unsupported filesystem entry {}", path.display()))); };
        if keep { out.push(PathInput { source: path, archive_path }); }
    }
    Ok(())
}

/// Recursively archive `folder` into an in-memory ZIP byte vector.
pub fn archive_dir(folder: impl AsRef<Path>, options: DirOptions) -> Result<Vec<u8>> {
    options.encode.validate()?;
    let folder = folder.as_ref();
    let root = if fs::symlink_metadata(folder)?.file_type().is_symlink() { fs::canonicalize(folder)? } else { folder.to_path_buf() };
    let mut inputs = Vec::new();
    walk_dir(&root, &dir_root_name(folder)?, true, options, &mut inputs)?;
    let mut output = Vec::new();
    create_to_writer(&inputs, &mut output, options.encode)?;
    Ok(output)
}
