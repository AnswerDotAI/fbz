---
title: Python API
description: Parallel compression, streaming readers, seekable indexed bzip2, and structural scanning
module: fbz
---

`fbz` exposes parallel compression, decompression, validation, and streaming reads for bzip2, gzip, and LZ4 streams, plus indexed seeking and block scanning for bzip2.

All functions accept `threads=0` to pick a worker count automatically and `memory_limit` (default 1 GiB) to bound scheduled in-flight work.

## One-shot compression, decompression, and validation

`compress` encodes bytes as `"bzip2"`, `"gzip"`, or `"lz4"`. `decompress` detects the stream format from magic bytes unless `format` is passed explicitly. `test` decodes and validates a path or bytes object without keeping the plaintext in memory.

```python
compressed = fbz.compress(b"hello world" * 1000, "gzip", level=6)
plain = fbz.decompress(compressed)
fbz.test("dump.xml.bz2")
```

{{< doc compress >}}

{{< doc decompress >}}

{{< doc test >}}

## Streaming reads

`open` returns a `Reader` (`io.RawIOBase`) that decodes a bzip2, gzip, or LZ4 file on demand without indexing first. Wrap it in `io.BufferedReader` for small reads. Complete stream checksums are validated at EOF, raising `BadCompressedFile` on corruption; closing a reader early cancels and joins its worker threads.

```python
import io

with io.BufferedReader(fbz.open("events.json.gz")) as f:
    header = f.read(4096)
```

{{< doc open >}}

{{< doc Reader >}}

{{< doc Reader.read >}}

{{< doc Reader.readinto >}}

## Seekable bzip2 and persistent indexes

`open_indexed` opens a bzip2 path or bytes object as a seekable `IndexedBzip2File` (`io.RawIOBase`). Without a saved index, opening runs a full validation pass to build the block index in memory. Use `build_index` to persist that index to disk; indexes bind to the exact source length and BLAKE3 hash so later opens verify identity without re-decoding the file and decode only the blocks needed for requested ranges.

Path sources are memory-mapped, while bytes-like sources stay in memory. `cache_limit` (default 64 MiB) bounds decoded block caching.

```python
fbz.build_index("dump.xml.bz2", "dump.xml.bz2.fbz2i")

with fbz.open_indexed("dump.xml.bz2", index="dump.xml.bz2.fbz2i") as f:
    f.seek(1_000_000_000)
    chunk = f.read(64 * 1024)
    print(f.tell(), f.size)
```

{{< doc build_index >}}

{{< doc open_indexed >}}

{{< doc IndexedBzip2File >}}

{{< doc IndexedBzip2File.seek >}}

{{< doc IndexedBzip2File.tell >}}

{{< doc IndexedBzip2File.size >}}

{{< doc IndexedBzip2File.index_bytes >}}

## Structural scanning

`scan` locates candidate bzip2 stream headers, block markers, and stream ends without decoding. Returned offsets are unvalidated candidates; use `test`, `decompress`, `build_index`, or a streaming reader when validation is required.

```python
import bz2

result = scan(bz2.compress(b"hello"))
assert result.blocks[0].bit_offset == 32
```

{{< doc scan >}}

## Helpers

{{< doc BadCompressedFile >}}

{{< doc bz2_crc32 >}}

{{< doc ScanResult >}}

{{< doc StreamHeaderCandidate >}}

{{< doc BlockCandidate >}}

{{< doc EndCandidate >}}
