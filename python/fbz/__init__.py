"""Parallel compression, streaming readers, seekable indexed bzip2, and structural scanning.

`fbz` exposes parallel compression, decompression, validation, and streaming reads for bzip2, gzip, and LZ4 streams, plus seekable block-indexed bzip2 access and structural scanning. All functions accept `threads=0` to choose a worker count automatically and `memory_limit` (default 1 GiB) to bound scheduled in-flight work.

```{python}
compressed = compress(b"hello world" * 100, "gzip", level=6)
assert decompress(compressed) == b"hello world" * 100
assert test(compressed) is None
assert scan(compress(b"hello", "bzip2")).blocks[0].bit_offset == 32
```

Corrupt compressed data or failed checksum validation raises `BadCompressedFile`, invalid formats or index options raise `ValueError`, mismatched in-memory/path index combinations raise `TypeError`, and I/O failures raise `OSError`.
"""
# - title: Python API

import io, os
from pathlib import Path
from typing import Literal, NamedTuple

from ._core import _IndexedReader, _Reader, __version__, _build_index, _compress, _decompress, _scan, _test_bytes, _test_path

__all__ = [
    "__version__", "DEFAULT_MEMORY_LIMIT", "DEFAULT_CACHE_LIMIT",
    "compress", "decompress", "test",
    "open", "Reader",
    "build_index", "open_indexed", "IndexedBzip2File",
    "scan",
    "BadCompressedFile", "bz2_crc32", "ScanResult", "StreamHeaderCandidate", "BlockCandidate", "EndCandidate",
]

DEFAULT_MEMORY_LIMIT = 1024 * 1024 * 1024
DEFAULT_CACHE_LIMIT = 64 * 1024 * 1024

Format = Literal["bzip2", "gzip", "lz4"]


"""## One-shot compression, decompression, and validation

`compress` encodes bytes as `"bzip2"`, `"gzip"`, or `"lz4"`. `decompress` detects the stream format from magic bytes unless `format` is passed explicitly. `test` decodes and validates a path or bytes object without keeping the plaintext in memory.
"""


def compress(
    data: bytes,                        # Raw bytes to compress
    format: Format,                     # Output compression format (`"bzip2"`, `"gzip"`, or `"lz4"`)
    *,
    threads: int = 0,                   # Worker thread count (`0` picks automatically)
    memory_limit: int = DEFAULT_MEMORY_LIMIT, # Byte budget for scheduled in-flight work
    level: int = None,                  # Format-specific compression level, or `None` for default
) -> bytes:
    "Compress `data` as bzip2, gzip, or LZ4."
    return _compress(data, format, threads, memory_limit, level)


def decompress(
    data: bytes,                        # Compressed stream bytes
    format: Format | None = None,       # Stream format, or `None` to detect from magic bytes
    *,
    threads: int = 0,                   # Worker thread count (`0` picks automatically)
    memory_limit: int = DEFAULT_MEMORY_LIMIT, # Byte budget for scheduled in-flight work
) -> bytes:
    "Decompress and validate bzip2, gzip, or LZ4 bytes, detecting the format from magic bytes unless `format` is given."
    return _decompress(data, format, threads, memory_limit)


def test(
    source: str | os.PathLike | bytes,  # Path or bytes-like compressed stream to validate
    format: Format | None = None,       # Stream format, or `None` to detect from magic bytes
    *,
    threads: int = 0,                   # Worker thread count (`0` picks automatically)
    memory_limit: int = DEFAULT_MEMORY_LIMIT, # Byte budget for scheduled in-flight work
) -> None:
    "Fully decode and validate a bzip2, gzip, or LZ4 `source`, returning `None` on success."
    if isinstance(source, (bytes, bytearray, memoryview)): _test_bytes(bytes(source), format, threads, memory_limit)
    else: _test_path(os.fspath(source), format, threads, memory_limit)


"""## Streaming reads

`open` returns a `Reader` (`io.RawIOBase`) that decodes a bzip2, gzip, or LZ4 file on demand without indexing first. Wrap it in `io.BufferedReader` for small reads. Stream checksums are validated at EOF; closing a reader early cancels and joins its worker threads.

```python
import io

with io.BufferedReader(open("events.json.gz")) as f:
    header = f.read(4096)
```
"""


def open(
    path: str | os.PathLike,            # Path to a bzip2, gzip, or LZ4 file
    *,
    format: Format | None = None,       # Stream format, or `None` to detect from magic bytes
    threads: int = 0,                   # Worker thread count (`0` picks automatically)
    memory_limit: int = DEFAULT_MEMORY_LIMIT, # Byte budget for scheduled in-flight work
) -> "Reader":
    "Open a bzip2, gzip, or LZ4 path as a streaming binary `Reader`."
    return Reader(path, format=format, threads=threads, memory_limit=memory_limit)


class Reader(io.RawIOBase):
    "Streaming binary `io.RawIOBase` reader for a bzip2, gzip, or LZ4 file."

    def __init__(
        self,
        path: str | os.PathLike,            # Path to a compressed file
        *,
        format: Format | None = None,       # Stream format, or `None` to detect from magic bytes
        threads: int = 0,                   # Worker thread count (`0` picks automatically)
        memory_limit: int = DEFAULT_MEMORY_LIMIT, # Byte budget for scheduled in-flight work
    ):
        super().__init__()
        self._reader = _Reader.from_path(os.fspath(path), format, threads, memory_limit)

    def readable(self) -> bool:
        "Return `True` (streams are readable)."
        return True

    def read(self, size: int = -1) -> bytes:
        "Read and return up to `size` decompressed bytes (`-1` reads to EOF)."
        self._checkClosed()
        return self._reader.read(size)

    def readinto(self, buffer) -> int:
        "Read decompressed bytes directly into writable `buffer`, returning bytes written."
        self._checkClosed()
        return self._reader.readinto(buffer)

    def close(self) -> None:
        "Close the reader, cancelling and joining any background worker threads."
        self._reader = None
        super().close()


"""## Seekable bzip2 and persistent indexes

`open_indexed` opens a bzip2 path or bytes object as a seekable `IndexedBzip2File` (`io.RawIOBase`). Without a saved index, opening runs a full validation pass to build the block index in memory. Use `build_index` to persist an index bound to the source's exact length and BLAKE3 hash so later opens decode only the blocks needed for requested ranges. Path sources are memory-mapped, while bytes-like sources stay in memory.

```python
build_index("dump.xml.bz2", "dump.xml.bz2.fbz2i")

with open_indexed("dump.xml.bz2", index="dump.xml.bz2.fbz2i") as f:
    f.seek(1_000_000_000)
    chunk = f.read(64 * 1024)
```
"""


def build_index(
    source: str | os.PathLike | bytes,  # Bzip2 path or bytes-like source to index
    path: str | os.PathLike | None = None, # Optional output file path to write the serialized index
    *,
    threads: int = 0,                   # Worker thread count (`0` picks automatically)
    memory_limit: int = DEFAULT_MEMORY_LIMIT, # Byte budget for scheduled in-flight work
) -> bytes: # Serialized binary block index
    "Fully validate `source` and return its source-bound binary block index, optionally writing it to `path`."
    if isinstance(source, (bytes, bytearray, memoryview)):
        reader = _IndexedReader.from_bytes(bytes(source), threads, memory_limit, None, DEFAULT_CACHE_LIMIT)
        encoded = reader.index_bytes()
    else: encoded = _build_index(os.fspath(source), threads, memory_limit)
    if path is not None: Path(path).write_bytes(encoded)
    return encoded


def open_indexed(
    source: str | os.PathLike | bytes,  # Bzip2 path or bytes-like source
    *,
    threads: int = 0,                   # Worker thread count (`0` picks automatically)
    index: str | os.PathLike | bytes | None = None, # Saved index path or bytes matching `source`
    memory_limit: int = DEFAULT_MEMORY_LIMIT, # Byte budget for scheduled in-flight work
    cache_limit: int = DEFAULT_CACHE_LIMIT,   # Byte budget for cached decoded blocks (default 64 MiB)
) -> "IndexedBzip2File":
    "Open a bzip2 path or bytes object as a seekable `IndexedBzip2File`."
    return IndexedBzip2File(source, threads=threads, index=index, memory_limit=memory_limit, cache_limit=cache_limit)


class IndexedBzip2File(io.RawIOBase):
    "Seekable binary `io.RawIOBase` reader backed by a validated bzip2 block index."

    def __init__(
        self,
        source: str | os.PathLike | bytes,  # Bzip2 path (memory-mapped) or bytes-like source
        *,
        threads: int = 0,                   # Worker thread count (`0` picks automatically)
        index: str | os.PathLike | bytes | None = None, # Saved index path or bytes (in-memory index requires bytes source)
        memory_limit: int = DEFAULT_MEMORY_LIMIT, # Byte budget for scheduled in-flight work
        cache_limit: int = DEFAULT_CACHE_LIMIT,   # Byte budget for cached decoded blocks (default 64 MiB)
    ):
        super().__init__()
        if isinstance(source, (bytes, bytearray, memoryview)):
            if index is not None and not isinstance(index, (bytes, bytearray, memoryview)): index = Path(index).read_bytes()
            self._reader = _IndexedReader.from_bytes(bytes(source), threads, memory_limit, index, cache_limit)
        else:
            if index is not None and isinstance(index, (bytes, bytearray, memoryview)):
                raise TypeError("an in-memory index requires an in-memory bzip2 source")
            index_path = None if index is None else os.fspath(index)
            self._reader = _IndexedReader.from_path(os.fspath(source), threads, memory_limit, index_path, cache_limit)

    def readable(self) -> bool:
        "Return `True` (indexed streams are readable)."
        return True

    def seekable(self) -> bool:
        "Return `True` (indexed streams support random access)."
        return True

    def read(self, size: int = -1) -> bytes:
        "Read and return up to `size` decompressed bytes from the current position (`-1` reads to EOF)."
        self._checkClosed()
        return self._reader.read(size)

    def readinto(self, buffer) -> int:
        "Read decompressed bytes into writable `buffer`, returning bytes written."
        data = self.read(len(buffer))
        buffer[:len(data)] = data
        return len(data)

    def seek(self, offset: int, whence: int = io.SEEK_SET) -> int:
        "Move the stream position to `offset` relative to `whence` and return the new absolute offset."
        self._checkClosed()
        return self._reader.seek(offset, whence)

    def tell(self) -> int:
        "Return the current uncompressed byte offset."
        self._checkClosed()
        return self._reader.tell()

    @property
    def size(self) -> int:
        "Total uncompressed length in bytes."
        self._checkClosed()
        return self._reader.size

    def index_bytes(self) -> bytes:
        "Serialize the in-memory block index to bytes for later reuse."
        self._checkClosed()
        return self._reader.index_bytes()

    def close(self) -> None:
        "Close the reader and release its decoded block cache and file mapping."
        self._reader = None
        super().close()


"""## Structural scanning

`scan` locates candidate bzip2 stream headers, block markers, and stream ends without decoding. Returned offsets are unvalidated candidates; use `test`, `decompress`, `build_index`, or `open` when validation is required.

```python
import bz2

res = scan(bz2.compress(b"hello"))
assert res.blocks[0].bit_offset == 32
```
"""


def scan(
    data: bytes, # Raw bytes to scan for bzip2 markers
) -> "ScanResult":
    "Find candidate bzip2 stream headers, bit-level block markers, and stream ends in `data` without decoding."
    streams, blocks, stream_ends = _scan(data)
    streams = [StreamHeaderCandidate(*item) for item in streams]
    blocks = [BlockCandidate(*item) for item in blocks]
    stream_ends = [EndCandidate(*item) for item in stream_ends]
    return ScanResult(streams, blocks, stream_ends)


"""## Helpers"""

from ._core import BadCompressedFile, bz2_crc32


class StreamHeaderCandidate(NamedTuple):
    "Candidate bzip2 stream header located by `scan`."
    byte_offset: int     # Byte offset of the `BZh` header
    block_size_100k: int # Block size digit (`1`..`9`, in 100 KB units)


class BlockCandidate(NamedTuple):
    "Candidate bzip2 block marker located by `scan`."
    bit_offset: int   # Bit offset of the 48-bit block magic
    expected_crc: int # 32-bit block CRC recorded in the header
    randomized: bool  # Whether the legacy randomized flag bit is set
    orig_ptr: int     # 24-bit Burrows-Wheeler origin pointer


class EndCandidate(NamedTuple):
    "Candidate bzip2 end-of-stream marker located by `scan`."
    bit_offset: int          # Bit offset of the 48-bit end-of-stream magic
    expected_stream_crc: int # Combined 32-bit stream CRC


class ScanResult(NamedTuple):
    "Candidate markers returned by `scan`."
    streams: list[StreamHeaderCandidate] # Candidate stream headers
    blocks: list[BlockCandidate]         # Candidate block markers
    stream_ends: list[EndCandidate]      # Candidate end-of-stream markers
