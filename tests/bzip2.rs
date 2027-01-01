#[cfg(feature = "index")] use std::io::{ErrorKind, Seek, SeekFrom};
use std::{io::Read, thread};

use crabz2::{Level, compress};
use fbz::{
    DecodeError, DecodeFormat, DecodeOptions, DecodeProgress, Error, MAX_DECODED_BLOCK, OutputSink, bz2_crc32, combine_stream_crc, decode_block,
    decode_bzip2_to_writer_with_progress, decompress, decompress_to_writer_with_progress, output_pipe,
};
#[cfg(feature = "index")] use fbz::{Index, IndexedReader, Source, build_index, decode_to_writer};

fn patterned(size: usize) -> Vec<u8> { (0..size).map(|index| ((index * 37 + index / 251) & 255) as u8).collect() }

#[test]
fn crc_known_values_and_stream_combine() {
    assert_eq!(bz2_crc32(b""), 0);
    assert_eq!(bz2_crc32(b"123456789"), 0xfc89_1918);
    assert_eq!(combine_stream_crc(0x8000_0001, 0x1234_5678), 0x1234_567b);
}

#[test]
fn decode_block_reads_single_block() {
    const HELLO: &[u8] = &[
        0x42, 0x5a, 0x68, 0x39, 0x31, 0x41, 0x59, 0x26, 0x53, 0x59, 0x71, 0x1c, 0x50, 0xc0, 0x00, 0x00, 0x03, 0xd9, 0x80, 0x00, 0x10, 0x40, 0x00, 0x10, 0x00,
        0x3a, 0x44, 0x90, 0x10, 0x20, 0x00, 0x31, 0x03, 0x40, 0xd0, 0x29, 0x80, 0x1e, 0xa2, 0xe0, 0x4c, 0xed, 0x69, 0xe0, 0xe1, 0x77, 0x24, 0x53, 0x85, 0x09,
        0x07, 0x11, 0xc5, 0x0c, 0x00,
    ];
    assert_eq!(decode_block(HELLO, 32, 356, 9, bz2_crc32(b"hello crabz2\n")).unwrap(), b"hello crabz2\n");
}

#[test]
fn decodes_multiblock_progress_concatenated_bounded_and_rejects_crc_corruption() {
    let plain = patterned(350_000);
    let compressed = compress(&plain, Level::FASTEST);
    for threads in [1, 2, 4, 0] {
        let options = DecodeOptions { format: DecodeFormat::Bzip2, threads, ..DecodeOptions::default() };
        assert_eq!(decompress(&compressed, options).unwrap(), plain);
    }
    for threads in [1, 4] {
        let options = DecodeOptions { format: DecodeFormat::Bzip2, threads, ..DecodeOptions::default() };
        let mut output = Vec::new();
        let mut reports = Vec::new();
        decompress_to_writer_with_progress(&compressed, &mut output, options, |progress| reports.push(progress)).unwrap();
        assert_eq!(output, plain);
        assert!(reports.len() >= 2 && reports[0].decoded_bytes > 0 && reports[0].decoded_bytes < plain.len() as u64);
        assert!(reports.windows(2).all(|pair| pair[0].compressed_bytes <= pair[1].compressed_bytes && pair[0].decoded_bytes <= pair[1].decoded_bytes));
        assert_eq!(reports.last(), Some(&DecodeProgress { compressed_bytes: compressed.len() as u64, decoded_bytes: plain.len() as u64 }));
    }

    // Leading empty stream followed by a multi-block stream exercises Assembler pause/resume and Bzip2Report.
    let mut leading_empty = compress(b"", Level::FASTEST);
    leading_empty.extend_from_slice(&compressed);
    let mut out = Vec::new();
    let report = decode_bzip2_to_writer_with_progress(&leading_empty, &mut out, DecodeOptions { threads: 4, ..DecodeOptions::default() }, |_| {}).unwrap();
    assert_eq!(out, plain);
    assert_eq!((report.source_len, report.decoded_len, report.streams.len()), (leading_empty.len() as u64, plain.len() as u64, 2));
    assert_eq!(report.streams[0].block_count, 0);

    let first = patterned(180_000);
    let second = patterned(70_000);
    let mut concat = compress(&first, Level::FASTEST);
    concat.extend_from_slice(&compress(&second, Level::BEST));
    let mut expected = first;
    expected.extend_from_slice(&second);
    #[cfg(feature = "index")]
    {
        let mut output = Vec::new();
        let index = decode_to_writer(&concat, &mut output, DecodeOptions::default()).unwrap();
        assert_eq!(output, expected);
        assert_eq!(index.streams.len(), 2);
        assert_eq!(index.decoded_len, expected.len() as u64);
        assert!(index.blocks.len() >= 3);
    }
    #[cfg(not(feature = "index"))]
    assert_eq!(decompress(&concat, DecodeOptions { format: DecodeFormat::Bzip2, ..DecodeOptions::default() }).unwrap(), expected);

    let mut short_streams = Vec::new();
    let mut short_expected = Vec::new();
    for stream in 0..32 {
        let piece = patterned(4_000 + stream * 31);
        short_streams.extend_from_slice(&compress(&piece, Level::BEST));
        short_expected.extend_from_slice(&piece);
    }
    let bounded = DecodeOptions { format: DecodeFormat::Bzip2, threads: 4, memory_limit: MAX_DECODED_BLOCK * 2 };
    assert_eq!(decompress(&short_streams, bounded).unwrap(), short_expected);

    let mut corrupt = compress(b"integrity matters", Level::BEST);
    let last = corrupt.len() - 2;
    corrupt[last] ^= 1;
    assert!(matches!(decompress(&corrupt, DecodeOptions { format: DecodeFormat::Bzip2, ..DecodeOptions::default() }), Err(Error::Decode { .. })));
    let overrun = include_bytes!("corpus/lbzip2/overrun2.bz2.bad");
    for threads in [1, 2] {
        let options = DecodeOptions { format: DecodeFormat::Bzip2, threads, ..DecodeOptions::default() };
        assert!(matches!(decompress(b"", options), Err(Error::Decode { bit_offset: 0, source: DecodeError::Truncated })));
        assert!(matches!(decompress(b"not bzip2", options), Err(Error::Decode { bit_offset: 0, source: DecodeError::InvalidMagic })));
        assert!(matches!(decompress(overrun, options), Err(Error::Decode { source: DecodeError::BlockOverflow, .. })));
    }
}

#[cfg(feature = "index")]
#[test]
fn index_roundtrip_tamper_and_indexed_reader_seeking() {
    let source = compress(b"", Level::FASTEST);
    let index = build_index(&source, DecodeOptions::default()).unwrap();
    let encoded = index.to_bytes();
    assert_eq!(Index::from_bytes(&encoded, &source).unwrap(), index);
    assert!(matches!(Index::from_bytes(&encoded, b"BZh8"), Err(Error::InvalidIndex(_))));
    let mut tampered = encoded;
    tampered[0] ^= 1;
    assert!(matches!(Index::from_bytes(&tampered, &source), Err(Error::InvalidIndex(_))));

    let plain: Vec<_> = (0..350_000).map(|index| ((index * 17 + index / 101) & 255) as u8).collect();
    let compressed = compress(&plain, Level::FASTEST);
    let mut reader = IndexedReader::from_bytes(compressed.clone(), DecodeOptions { threads: 2, ..DecodeOptions::default() }).unwrap();
    assert!(reader.index().blocks.len() >= 3);
    for &(position, count) in &[(0, 17), (99_990, 40), (170_123, 8192), (349_990, 20)] {
        reader.seek(SeekFrom::Start(position as u64)).unwrap();
        let mut actual = vec![0; count];
        let got = reader.read(&mut actual).unwrap();
        assert_eq!(&actual[..got], &plain[position..(position + count).min(plain.len())]);
    }
    assert_eq!(reader.seek(SeekFrom::End(-10)).unwrap(), plain.len() as u64 - 10);

    let encoded_index = reader.index().to_bytes();
    let mut loaded = IndexedReader::from_bytes_with_index(compressed.clone(), &encoded_index).unwrap().with_cache_limit(0);
    let mut actual = Vec::new();
    loaded.read_to_end(&mut actual).unwrap();
    assert_eq!(actual, plain);
    assert!(matches!(IndexedReader::from_index(Source::from_bytes(b"short".to_vec()), reader.index().clone()), Err(Error::InvalidIndex(_))));

    // Internally inconsistent indexes are rejected fail-fast at `from_index`.
    for mutate in [
        (|idx: &mut Index| idx.blocks[0].decoded_len -= 1) as fn(&mut Index), |idx| idx.blocks[1].compressed_start_bit = idx.blocks[0].compressed_end_bit - 1,
        |idx| idx.streams[0].compressed_header_byte = idx.source_len + 1, |idx| idx.blocks[0].stream = 99,
    ] {
        let mut index = reader.index().clone();
        mutate(&mut index);
        assert!(matches!(IndexedReader::from_index(Source::from_bytes(compressed.clone()), index), Err(Error::InvalidIndex(_))));
    }

    // Self-consistent indexes that disagree with the compressed block still fail on read.
    for corrupt_crc in [true, false] {
        let mut index = reader.index().clone();
        if corrupt_crc { index.blocks[0].expected_crc ^= 1; } else {
            index.blocks[0].decoded_len -= 1;
            for block in &mut index.blocks[1..] { block.decoded_start -= 1; }
            index.streams[0].decoded_len -= 1;
            index.decoded_len -= 1;
        }
        let mut bad = IndexedReader::from_index(Source::from_bytes(compressed.clone()), index).unwrap().with_cache_limit(0);
        assert_eq!(bad.read_to_end(&mut Vec::new()).unwrap_err().kind(), ErrorKind::InvalidData);
    }
}

#[test]
fn output_pipe_transfers_owned_slices_across_threads() {
    let (mut writer, mut reader) = output_pipe();
    let worker = thread::spawn(move || writer.write_owned_from(vec![1, 2, 3, 4], 1).unwrap());
    let mut output = [0; 3];
    assert_eq!(reader.read(&mut output).unwrap(), 3);
    assert_eq!(output, [2, 3, 4]);
    worker.join().unwrap();
}
