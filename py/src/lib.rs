use std::{io::{self, ErrorKind, Read, Seek, SeekFrom}, path::PathBuf, sync::Mutex};

use fbz::{DecodeFormat, DecodeOptions, EncodeFormat, EncodeOptions, Error, Index, IndexedReader, Reader, Source};
use pyo3::{buffer::PyBuffer, create_exception, exceptions::{PyOSError, PyTypeError, PyValueError}, prelude::*, pybacked::PyBackedBytes};

create_exception!(fbz, BadCompressedFile, PyOSError, "Raised when compressed input or stream checksum validation fails.");

fn decode_options(format: Option<&str>, threads: usize, memory_limit: usize) -> PyResult<DecodeOptions> {
    let format = match format {
        None | Some("auto") => DecodeFormat::Auto, Some("bzip2") => DecodeFormat::Bzip2, Some("gzip") => DecodeFormat::Gzip, Some("lz4") => DecodeFormat::Lz4,
        Some(_) => return Err(PyValueError::new_err("format must be 'bzip2', 'gzip', 'lz4', or None"))
    };
    Ok(DecodeOptions { format, threads, memory_limit })
}

fn python_error(error: Error) -> PyErr {
    match error {
        Error::Io(source) => PyOSError::new_err(source.to_string()),
        Error::InvalidConfiguration(message) | Error::InvalidIndex(message) => PyValueError::new_err(message),
        error => BadCompressedFile::new_err(error.to_string()),
    }
}

fn python_read_error(error: io::Error) -> PyErr {
    match error.kind() {
        ErrorKind::InvalidData => BadCompressedFile::new_err(error.to_string()), ErrorKind::InvalidInput => PyValueError::new_err(error.to_string()),
        _ => PyOSError::new_err(error.to_string())
    }
}

/// `bytes`, or the path of a file to map into memory.
#[derive(FromPyObject)]
enum Input { #[pyo3(transparent)] Bytes(PyBackedBytes), #[pyo3(transparent)] Path(PathBuf) }

impl Input {
    fn open(self) -> io::Result<Source> { match self { Self::Bytes(data) => Ok(Source::from_shared(data)), Self::Path(path) => Source::open(path) } }
}

#[pyfunction(name = "_scan")]
#[allow(clippy::type_complexity)]
fn py_scan(data: &[u8]) -> PyResult<(Vec<(u64, u8)>, Vec<(u64, u32, bool, u32)>, Vec<(u64, u32)>)> {
    let result = fbz::scan(data).map_err(|err| PyValueError::new_err(err.to_string()))?;
    let streams = result.streams.into_iter().map(|stream| (stream.byte_offset, stream.block_size_100k)).collect();
    let blocks = result.blocks.into_iter().map(|block| (block.bit_offset, block.expected_crc, block.randomized, block.orig_ptr)).collect();
    let stream_ends = result.stream_ends.into_iter().map(|end| (end.bit_offset, end.expected_stream_crc)).collect();
    Ok((streams, blocks, stream_ends))
}

/// Compute the bzip2 CRC-32 checksum for `data`.
#[pyfunction(name = "bz2_crc32")]
fn py_bz2_crc32(data: &[u8]) -> u32 { fbz::bz2_crc32(data) }

#[pyfunction(name = "_decompress")]
fn py_decompress(py: Python<'_>, data: &[u8], format: Option<&str>, threads: usize, memory_limit: usize) -> PyResult<Vec<u8>> {
    let options = decode_options(format, threads, memory_limit)?;
    py.detach(|| fbz::decompress(data, options)).map_err(python_error)
}

#[pyfunction(name = "_compress")]
fn py_compress(py: Python<'_>, data: &[u8], format: &str, threads: usize, memory_limit: usize, level: Option<u8>) -> PyResult<Vec<u8>> {
    let format = match format {
        "bzip2" => EncodeFormat::Bzip2, "gzip" => EncodeFormat::Gzip, "lz4" => EncodeFormat::Lz4,
        _ => return Err(PyValueError::new_err("format must be 'bzip2', 'gzip', or 'lz4'"))
    };
    py.detach(|| fbz::compress(data, format, EncodeOptions { threads, memory_limit, level })).map_err(python_error)
}

#[pyfunction(name = "_test")]
fn py_test(py: Python<'_>, source: Input, format: Option<&str>, threads: usize, memory_limit: usize) -> PyResult<()> {
    let options = decode_options(format, threads, memory_limit)?;
    py.detach(|| match source {
        Input::Bytes(data) => fbz::decompress_to_writer(&data, &mut io::sink(), options),
        Input::Path(path) => {
            let source = Source::open(&path)?;
            let format = options.format.detect_path(&path, source.as_slice())?;
            fbz::decode_stream_to_sink_with_progress(format, source.as_slice(), &mut fbz::WriterSink::new(io::sink()), options, |_| {})
        }
    }).map_err(python_error)
}

#[pyclass(name = "_Reader")]
struct PyReader(Mutex<Reader>);

const PY_READINTO_CHUNK: usize = 1024 * 1024;

#[pymethods]
impl PyReader {
    #[new]
    fn new(path: PathBuf, format: Option<&str>, threads: usize, memory_limit: usize) -> PyResult<Self> {
        Ok(Self(Mutex::new(Reader::open(path, decode_options(format, threads, memory_limit)?).map_err(python_error)?)))
    }

    /// A negative size reads to the end.
    fn read(&self, py: Python<'_>, size: i64) -> PyResult<Vec<u8>> {
        py.detach(|| {
            let mut reader = self.0.lock().unwrap();
            let mut output = Vec::new();
            if let Ok(size) = usize::try_from(size) {
                output.resize(size, 0);
                let count = reader.read(&mut output)?;
                output.truncate(count);
            } else { reader.read_to_end(&mut output)?; }
            Ok(output)
        }).map_err(python_read_error)
    }

    fn readinto(&self, py: Python<'_>, buffer: PyBuffer<u8>) -> PyResult<usize> {
        if buffer.readonly() || !buffer.is_c_contiguous() { return Err(PyTypeError::new_err("readinto() requires a writable, contiguous byte buffer")); }
        let mut output = vec![0; buffer.item_count().min(PY_READINTO_CHUNK)];
        let count = py.detach(|| self.0.lock().unwrap().read(&mut output)).map_err(python_read_error)?;
        // SAFETY: the live buffer export pins writable, contiguous storage, and count fits both allocations.
        // The fresh output cannot overlap it. Copy only with the GIL (required by this module), without Python calls or Rust references to its storage.
        if count != 0 {
            unsafe { std::ptr::copy_nonoverlapping(output.as_ptr(), buffer.as_slice_ptr().unwrap().as_ptr().cast::<u8>(), count); }
        }
        Ok(count)
    }
}

#[pyclass(name = "_IndexedReader")]
struct PyIndexedReader(Mutex<IndexedReader>);

#[pymethods]
impl PyIndexedReader {
    #[new]
    fn new(py: Python<'_>, source: Input, threads: usize, memory_limit: usize, index: Option<Input>, cache_limit: usize) -> PyResult<Self> {
        let options = DecodeOptions { threads, memory_limit, ..DecodeOptions::default() };
        py.detach(|| {
            let source = source.open()?;
            let index = index.map(|index| match index {
                Input::Bytes(bytes) => Index::from_bytes(&bytes, source.as_slice()), Input::Path(path) => Index::load(path, source.as_slice())
            }).transpose()?;
            IndexedReader::from_source(source, index, options, cache_limit)
        }).map(|reader| Self(Mutex::new(reader))).map_err(python_error)
    }

    /// A negative size reads to the end.
    fn read(&self, py: Python<'_>, size: i64) -> PyResult<Vec<u8>> {
        py.detach(|| {
            let mut reader = self.0.lock().unwrap();
            let size = u64::try_from(size).unwrap_or(u64::MAX).min(reader.size() - reader.position());
            let mut output = vec![0; size as usize];
            reader.read_exact(&mut output)?;
            Ok(output)
        }).map_err(python_read_error)
    }

    fn seek(&self, py: Python<'_>, offset: i64, whence: i32) -> PyResult<u64> {
        let position = match whence {
            // A negative offset turns into one past any end, which `IndexedReader` rejects.
            0 => SeekFrom::Start(offset as u64),
            1 => SeekFrom::Current(offset),
            2 => SeekFrom::End(offset),
            _ => return Err(PyOSError::new_err("invalid whence")),
        };
        py.detach(|| self.0.lock().unwrap().seek(position)).map_err(|error| PyOSError::new_err(error.to_string()))
    }

    fn tell(&self) -> u64 { self.0.lock().unwrap().position() }

    #[getter]
    fn size(&self) -> u64 { self.0.lock().unwrap().size() }

    fn index_bytes(&self) -> Vec<u8> { self.0.lock().unwrap().index().to_bytes() }
}

#[pymodule(gil_used = true)]
fn _core(m: &Bound<'_, PyModule>) -> PyResult<()> {
    m.add_function(wrap_pyfunction!(py_scan, m)?)?;
    m.add_function(wrap_pyfunction!(py_bz2_crc32, m)?)?;
    m.add_function(wrap_pyfunction!(py_decompress, m)?)?;
    m.add_function(wrap_pyfunction!(py_compress, m)?)?;
    m.add_function(wrap_pyfunction!(py_test, m)?)?;
    m.add("DEFAULT_MEMORY_LIMIT", fbz::DEFAULT_MEMORY_LIMIT)?;
    m.add("DEFAULT_CACHE_LIMIT", fbz::DEFAULT_CACHE_LIMIT)?;
    m.add_class::<PyReader>()?;
    m.add_class::<PyIndexedReader>()?;
    m.add("BadCompressedFile", m.py().get_type::<BadCompressedFile>())?;
    m.add("__version__", env!("CARGO_PKG_VERSION"))
}
