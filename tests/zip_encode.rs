mod support;

use std::{fs, path::PathBuf, process::Command};

use fbz::{EncodeOptions, zip::{PathInput, create_to_writer}};

#[test]
fn zip_encoder_roundtrips_files_and_directories() {
    let directory = tempfile::tempdir().unwrap();
    let source = directory.path().join("source");
    fs::create_dir(&source).unwrap();
    fs::write(source.join("small.txt"), b"small contents").unwrap();
    fs::write(source.join("repeated.bin"), b"repeat me".repeat(200_000)).unwrap();
    fs::write(source.join("not-selected.txt"), b"must not be recursively included").unwrap();

    let mut encoded = Vec::new();
    let report = create_to_writer(
        &["", "small.txt", "repeated.bin"].map(|name| PathInput { source: source.join(name), archive_path: PathBuf::from("bundle").join(name) }), &mut encoded,
        EncodeOptions { threads: 4, memory_limit: 64 * 1024 * 1024, level: Some(6) }).unwrap();
    assert_eq!(report.entries, 3);

    let path = directory.path().join("archive.zip");
    fs::write(&path, encoded).unwrap();
    assert!(Command::new("unzip").args(["-t", path.to_str().unwrap()]).status().unwrap().success());
    let small = Command::new("unzip").args(["-p", path.to_str().unwrap(), "bundle/small.txt"]).output().unwrap();
    assert!(small.status.success());
    assert_eq!(small.stdout, b"small contents");
    let repeated = Command::new("unzip").args(["-p", path.to_str().unwrap(), "bundle/repeated.bin"]).output().unwrap();
    assert!(repeated.status.success());
    assert_eq!(repeated.stdout, b"repeat me".repeat(200_000));

    let tiny = EncodeOptions { threads: 4, memory_limit: 512, level: None };
    let dirs = [PathInput { source: source.clone(), archive_path: "a".into() }, PathInput { source: directory.path().into(), archive_path: "b".into() }];
    assert_eq!(create_to_writer(&dirs, &mut Vec::new(), tiny).unwrap().entries, 2);
    let mut partial = Vec::new();
    assert!(
        create_to_writer(&[dirs[0].clone(), PathInput { source: source.join("small.txt"), archive_path: "a/small.txt".into() }], &mut partial, tiny).is_err()
    );
    assert!(partial.is_empty());
}

#[test]
fn zip_encoder_uses_parallel_deflate_for_a_large_entry() {
    let directory = tempfile::tempdir().unwrap();
    let source = directory.path().join("large.bin");
    let plain = support::patterned_bytes(20 * 1024 * 1024);
    fs::write(&source, &plain).unwrap();
    let mut encoded = Vec::new();
    create_to_writer(
        &[PathInput { source, archive_path: PathBuf::from("large.bin") }], &mut encoded,
        EncodeOptions { threads: 4, memory_limit: 64 * 1024 * 1024, level: Some(3) }).unwrap();
    let path = directory.path().join("large.zip");
    fs::write(&path, encoded).unwrap();
    let decoded = Command::new("unzip").args(["-p", path.to_str().unwrap(), "large.bin"]).output().unwrap();
    assert!(decoded.status.success());
    assert_eq!(decoded.stdout, plain);
}

#[test]
fn zip_stored_entries_are_readable_from_a_stream() {
    let directory = tempfile::tempdir().unwrap();
    let files: [(&str, &[u8]); 2] = [("empty", b""), ("stored", b"incompressible")];
    for (name, bytes) in files { fs::write(directory.path().join(name), bytes).unwrap(); }
    let mut encoded = Vec::new();
    let inputs = files.map(|(name, _)| PathInput { source: directory.path().join(name), archive_path: name.into() });
    create_to_writer(&inputs, &mut encoded, EncodeOptions::default()).unwrap();
    let mut stream = encoded.as_slice();
    for (name, bytes) in files {
        let file = zip::read::read_zipfile_from_stream(&mut stream).unwrap().unwrap();
        assert_eq!((file.name(), file.crc32(), file.size()), (name, fbz::gzip::crc32(bytes), bytes.len() as u64));
    }
}
