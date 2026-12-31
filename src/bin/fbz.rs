use fbz::{EncodeFormat, Result};
use fs::File;
use io::ErrorKind;
use std::env;
#[path = "fbz/archive_create.rs"] mod archive_create;
#[path = "fbz/archive_extract.rs"] mod archive_extract;
#[path = "fbz/tar_create.rs"] mod tar_create;
#[path = "fbz/tar_extract.rs"] mod tar_extract;
#[path = "fbz/zip_extract.rs"] mod zip_extract;

use std::{fs, io::{self, IsTerminal, Read, Write}, path::{Path, PathBuf}, process::ExitCode, time::{Duration, Instant}};

use clap::{Args, CommandFactory, Parser, Subcommand, ValueEnum};
use fbz::{
    Bzip2Layout, DecodeOptions, DecodeProgress, EncodeOptions, EncodeProgress, Error, Format, Index, OutputSink, Source, StreamIndex, WriterSink,
    decode_layout_with_progress, decode_stream_to_sink_with_progress, decode_to_writer_with_progress, gzip, lz4,
};
use serde::Serialize;
use serde_json::{Value, json};

#[derive(Parser)]
#[command(
    version,
    about = "Fast parallel compression and decompression with safe archive handling",
    long_about = "Parallel compression and decompression for bzip2, gzip, and LZ4, plus compressed-tar and ZIP archives. A path without a command defaults to decompression.",
    after_help = r#"Run fbz <command> -h for its full options (e.g. fbz c -h, fbz d -h).

Examples:
  fbz dump.xml.bz2                       Write dump.xml (implicit decompression)
  fbz d backup.tgz -C restored           Extract into restored/
  fbz c src docs -o source.zip -i -E .git Create a filtered archive
  fbz c src -o src.tar.gz -ni            Preview archive contents
  fbz l --json data.gz                   Show the validated layout as JSON
  fbz test archive.tar.bz2               Validate without writing output
  fbz index dump.xml.bz2                 Build a bzip2 seek index"#
)]
struct Cli { #[command(flatten)] common: Common, #[command(subcommand)] command: Command }

#[derive(Args)]
struct Common {
    /// Compression or decompression workers; 0 selects automatically.
    #[arg(short = 'P', long, default_value_t = 0, global = true)] threads: usize,
    /// Maximum in-flight codec memory budget; accepts binary size suffixes.
    #[arg(long, default_value = "1G", value_parser = parse_size, global = true)] memory_limit: usize,
    /// Suppress progress, skip notices, and the dry-run summary.
    #[arg(short, long, global = true)] quiet: bool,
}

#[derive(Subcommand)]
enum Command {
    /// Compress files or create a tar/ZIP archive.
    /// Output (-o), format, level (-l), filters (-i/-E/-e), dry-run (-n)
    #[command(visible_alias = "c", verbatim_doc_comment)] Compress(CompressArgs),
    /// Decompress files or extract archives; also the default for bare paths.
    /// Output (-o/-C), extraction (-x), overwrite, removal, size limit
    #[command(visible_alias = "d", verbatim_doc_comment)] Decompress(DecompressArgs),
    /// Validate and list codec structure or ZIP entries.
    /// JSON (--json), size limit (--max-output)
    #[command(visible_alias = "l", verbatim_doc_comment)] List(ListArgs),
    /// Fully decode and validate checksums without writing output.
    /// Size limit (--max-output)
    #[command(verbatim_doc_comment)] Test(TestArgs),
    /// Build validated, source-bound .fbz2i indexes for bzip2 inputs.
    /// Output (-o), overwrite, skip existing, size limit
    #[command(verbatim_doc_comment)] Index(IndexArgs),
}

#[derive(Args)]
struct WriteArgs {
    /// Write to PATH or stdout (-).
    #[arg(short, long)] output: Option<PathBuf>,
    /// Replace existing output files or archive entries.
    #[arg(short, long, conflicts_with = "skip_existing")] force: bool,
    /// Skip existing output files; unavailable during extraction.
    #[arg(long)] skip_existing: bool,
}

#[derive(Args)]
struct CompressArgs {
    /// Input files, or - for a standalone byte stream.
    #[arg(required = true, num_args = 1..)] inputs: Vec<String>, #[command(flatten)] write: WriteArgs,
    /// Compression format; inferred from -o when possible.
    #[arg(long, value_enum)] format: Option<CompressionFormat>,
    /// Compression level from 1 (fastest) through 9 (smallest); format-specific default.
    #[arg(short = 'l', long)] level: Option<u8>,
    /// Put generated files in DIRECTORY.
    #[arg(short = 'C', long = "output-dir", conflicts_with = "output")] output_dir: Option<PathBuf>,
    /// Remove inputs after successful standalone compression; not archive creation.
    #[arg(long = "rm")] remove_input: bool, #[command(flatten)] filters: archive_create::Filters,
}

#[derive(Args)]
struct DecompressArgs {
    /// Input files, or - for stdin.
    #[arg(required = true, num_args = 1..)] inputs: Vec<String>, #[command(flatten)] write: WriteArgs,
    /// Put generated files or extracted archive entries in DIRECTORY.
    #[arg(short = 'C', long = "output-dir", conflicts_with = "output")] output_dir: Option<PathBuf>,
    /// Force tar or ZIP extraction for stdin or an unusual filename.
    #[arg(short = 'x', long, conflicts_with_all = ["output", "skip_existing"])] extract: bool,
    /// Remove inputs after successful decoding or extraction.
    #[arg(long = "rm")] remove_input: bool,
    /// Maximum decoded bytes per input; accepts binary size suffixes.
    #[arg(long, value_parser = parse_size)] max_output: Option<usize>,
}

#[derive(Args)]
struct ListArgs {
    /// Input files to validate and list.
    #[arg(required = true, num_args = 1..)] inputs: Vec<String>,
    /// Emit the validated layout as JSON.
    #[arg(long)] json: bool,
    /// Maximum decoded bytes per input; accepts binary size suffixes.
    #[arg(long, value_parser = parse_size)] max_output: Option<usize>,
}

#[derive(Args)]
struct TestArgs {
    /// Input files, or - for stdin.
    #[arg(required = true, num_args = 1..)] inputs: Vec<String>,
    /// Maximum decoded bytes per input; accepts binary size suffixes.
    #[arg(long, value_parser = parse_size)] max_output: Option<usize>,
}

#[derive(Args)]
struct IndexArgs {
    /// Bzip2 input files.
    #[arg(required = true, num_args = 1..)] inputs: Vec<String>, #[command(flatten)] write: WriteArgs,
    /// Maximum decoded bytes per input; accepts binary size suffixes.
    #[arg(long, value_parser = parse_size)] max_output: Option<usize>,
}

// Find the first positional without mistaking an option value for a command.
// Clap's schema is the source of truth for both aliases and value-taking options.
fn cli_args() -> Vec<std::ffi::OsString> {
    let mut args: Vec<_> = env::args_os().collect();
    let mut schema = Cli::command();
    schema.build();
    let flags: Vec<_> = schema.get_arguments().chain(schema.get_subcommands().flat_map(|cmd| cmd.get_arguments())).collect();
    let mut skip_value = false;
    let mut implicit = args.len() > 1;
    for arg in &args[1..] {
        if skip_value { skip_value = false; continue; }
        let text = arg.to_string_lossy();
        if matches!(text.as_ref(), "-h" | "--help" | "-V" | "--version") { implicit = false; break; }
        if text == "--" { break; }
        if let Some(long) = text.strip_prefix("--") {
            skip_value = flags.iter().any(|flag| flag.get_long() == Some(long) && flag.get_action().takes_values());
        } else if let Some(short) = text.strip_prefix('-').filter(|short| !short.is_empty()) {
            let mut chars = short.chars().peekable();
            while let Some(ch) = chars.next() {
                if flags.iter().any(|flag| flag.get_short() == Some(ch) && flag.get_action().takes_values()) { skip_value = chars.peek().is_none(); break; }
            }
        } else {
            implicit = !schema.get_subcommands().any(|cmd| cmd.get_name() == text || cmd.get_all_aliases().any(|alias| alias == text));
            break;
        }
    }
    if implicit { args.insert(1, "decompress".into()); }
    args
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, ValueEnum)]
enum CompressionFormat { Bzip2, Gzip, Lz4, TarBzip2, TarGzip, TarLz4, Zip }

impl CompressionFormat {
    fn from_path(path: &Path) -> Option<Self> {
        let tar = is_tar_archive(&path.to_string_lossy());
        Some(match Format::from_path(path)? {
            Format::Bzip2 => { if tar { Self::TarBzip2 } else { Self::Bzip2 } } Format::Gzip => { if tar { Self::TarGzip } else { Self::Gzip } }
            Format::Lz4 => { if tar { Self::TarLz4 } else { Self::Lz4 } } Format::Zip => Self::Zip
        })
    }

    fn suffix(self) -> &'static str {
        match self {
            Self::Bzip2 => ".bz2", Self::Gzip => ".gz", Self::Lz4 => ".lz4", Self::TarBzip2 => ".tar.bz2", Self::TarGzip => ".tar.gz",
            Self::TarLz4 => ".tar.lz4", Self::Zip => ".zip"
        }
    }
}

fn main() -> ExitCode {
    match run(Cli::parse_from(cli_args())) { Ok(()) => ExitCode::SUCCESS, Err(error) => { eprintln!("fbz: {error}"); ExitCode::from(exit_status(&error)) } }
}

fn run(cli: Cli) -> Result<()> {
    let common = &cli.common;
    let options = DecodeOptions { threads: common.threads, memory_limit: common.memory_limit, ..DecodeOptions::default() };
    match &cli.command {
        Command::Compress(args) => {
            run_compress(args, EncodeOptions { threads: common.threads, memory_limit: common.memory_limit, level: args.level }, common.quiet)
        }
        Command::Decompress(args) => run_decode(args, options, common.quiet),
        Command::List(args) => run_list(args, options, common.quiet),
        Command::Index(args) => run_index(args, options, common.quiet),
        Command::Test(args) => {
            validate_inputs(&args.inputs, true)?;
            for input in &args.inputs { DecodeInput::open(input, options, args.max_output, common.quiet)?.test()?; }
            Ok(())
        }
    }
}

fn validate_inputs(inputs: &[String], stdin: bool) -> Result<()> {
    if inputs.iter().any(|input| input == "-") {
        if !stdin { return Err(invalid("stdin is not supported for this command")); }
        if inputs.len() != 1 { return Err(invalid("stdin must be the only input")); }
    }
    Ok(())
}

fn require_single_output(write: &WriteArgs, inputs: &[String]) -> Result<()> {
    if write.output.is_some() && inputs.len() != 1 { return Err(invalid("--output requires exactly one input")); }
    Ok(())
}

fn compression_format(cli: &CompressArgs) -> Result<CompressionFormat> {
    let inferred = cli.write.output.as_deref().filter(|path| *path != Path::new("-")).and_then(CompressionFormat::from_path);
    match (cli.format, inferred) {
        (Some(explicit), Some(inferred)) if explicit != inferred => Err(invalid("--format conflicts with the --output filename")),
        (Some(explicit), _) | (None, Some(explicit)) => Ok(explicit),
        (None, None) => Err(invalid("compression format must be selected by --format or the --output filename")),
    }
}

/// `input`, moved to `directory` if there is one, with trailing path separators normalized.
fn placed(input: &str, directory: Option<&Path>) -> PathBuf {
    let input = Path::new(input).components().as_path();
    directory.map_or_else(|| input.into(), |directory| directory.join(input.file_name().unwrap_or(input.as_os_str())))
}

fn append_suffix(path: PathBuf, suffix: &str) -> PathBuf {
    let mut os = path.into_os_string();
    os.push(suffix);
    os.into()
}

fn compressed_output(input: &str, format: CompressionFormat, directory: Option<&Path>) -> PathBuf { append_suffix(placed(input, directory), format.suffix()) }

fn run_compress(cli: &CompressArgs, options: EncodeOptions, quiet: bool) -> Result<()> {
    validate_inputs(&cli.inputs, true)?;
    let format = compression_format(cli)?;
    let codec = match format {
        CompressionFormat::Bzip2 => EncodeFormat::Bzip2, CompressionFormat::Gzip => EncodeFormat::Gzip, CompressionFormat::Lz4 => EncodeFormat::Lz4,
        CompressionFormat::TarBzip2 => return compress_archive(cli, format, Some(EncodeFormat::Bzip2), options, quiet),
        CompressionFormat::TarGzip => return compress_archive(cli, format, Some(EncodeFormat::Gzip), options, quiet),
        CompressionFormat::TarLz4 => return compress_archive(cli, format, Some(EncodeFormat::Lz4), options, quiet),
        CompressionFormat::Zip => return compress_archive(cli, format, None, options, quiet)
    };
    if cli.filters.is_set() { return Err(invalid("archive selection options require tar or ZIP compression")); }
    require_single_output(&cli.write, &cli.inputs)?;
    compress_streams(cli, format, codec, options, quiet)
}

fn archive_output(cli: &CompressArgs, format: CompressionFormat) -> Result<PathBuf> {
    cli.write.output.clone().or_else(|| {
        (cli.inputs.len() == 1 && cli.inputs[0] != "-" && Path::new(&cli.inputs[0]).file_name().is_some())
            .then(|| compressed_output(&cli.inputs[0], format, cli.output_dir.as_deref()))
    }).ok_or_else(|| invalid("archive compression requires --output for multiple inputs or '.'"))
}

fn compress_archive(cli: &CompressArgs, format: CompressionFormat, tar_codec: Option<EncodeFormat>, options: EncodeOptions, quiet: bool) -> Result<()> {
    if cli.remove_input { return Err(invalid("--rm is not supported when creating archives")); }
    let output = archive_output(cli, format)?;
    let policy = archive_create::SkipPolicy { skip: cli.filters.skip_unreadable, quiet };
    let inputs = archive_create::select(&cli.inputs, &cli.filters, &output, policy)?;
    if cli.filters.dry_run { return archive_create::preview(&inputs, &output, quiet); }
    if let Some(directory) = &cli.output_dir { fs::create_dir_all(directory)?; }
    write_output(&output, None, &cli.write, quiet, |writer| match tar_codec {
        None => fbz::zip::create_to_writer(&inputs, writer, options).map(drop), Some(codec) => tar_create::pack(codec, &inputs, writer, options, policy)
    }).map(drop)
}

fn compress_streams(cli: &CompressArgs, format: CompressionFormat, codec: EncodeFormat, options: EncodeOptions, quiet: bool) -> Result<()> {
    if let Some(directory) = &cli.output_dir { fs::create_dir_all(directory)?; }
    for input in &cli.inputs {
        let output =
            cli.write.output.clone().unwrap_or_else(|| if input == "-" { "-".into() } else { compressed_output(input, format, cli.output_dir.as_deref()) });
        convert(input, &output, &cli.write, cli.remove_input, quiet, |mut writer| {
            let (mut source, total): (Box<dyn Read>, _) = if input == "-" { (Box::new(io::stdin().lock()), 0) } else {
                let file = File::open(input)?;
                let total = file.metadata()?.len();
                (Box::new(file), total)
            };
            let mut display = ProgressDisplay::new(input, total, quiet || total == 0);
            fbz::compress_to_writer_with_progress(&mut source, &mut writer, codec, options, |progress| display.update_encode(progress)).map(drop)
        })?;
    }
    Ok(())
}

fn should_extract(cli: &DecompressArgs, input: &str) -> bool { cli.extract || (cli.write.output.is_none() && is_archive(input)) }

fn run_decode(cli: &DecompressArgs, options: DecodeOptions, quiet: bool) -> Result<()> {
    validate_inputs(&cli.inputs, true)?;
    require_single_output(&cli.write, &cli.inputs)?;
    if cli.write.output.is_some() && cli.inputs.iter().any(|input| is_zip_archive(input)) { return Err(invalid("--output is not supported for ZIP archives")); }
    if cli.write.skip_existing && cli.inputs.iter().any(|input| should_extract(cli, input)) {
        return Err(invalid("--skip-existing is not supported when extracting archives"));
    }
    if let Some(directory) = &cli.output_dir { fs::create_dir_all(directory)?; }
    for input in &cli.inputs {
        let open = || DecodeInput::open(input, options, cli.max_output, quiet);
        if should_extract(cli, input) {
            open()?.extract(cli.output_dir.as_deref().unwrap_or(Path::new(".")), cli.write.force)?;
            if cli.remove_input && input != "-" { fs::remove_file(input)?; }
            continue;
        }
        let output =
            cli.write.output.clone().unwrap_or_else(|| if input == "-" { "-".into() } else { default_output(&placed(input, cli.output_dir.as_deref())) });
        convert(input, &output, &cli.write, cli.remove_input, quiet, |writer| open()?.decode(&mut WriterSink::new(writer)))?;
    }
    Ok(())
}

fn run_index(cli: &IndexArgs, options: DecodeOptions, quiet: bool) -> Result<()> {
    validate_inputs(&cli.inputs, false)?;
    require_single_output(&cli.write, &cli.inputs)?;
    for input in &cli.inputs {
        let output = cli.write.output.clone().unwrap_or_else(|| append_suffix(PathBuf::from(input), ".fbz2i"));
        write_output(&output, None, &cli.write, quiet, |writer| {
            let index = DecodeInput::open(input, options, cli.max_output, quiet)?.index()?;
            writer.write_all(&index.to_bytes()).map_err(Error::from)
        })?;
    }
    Ok(())
}

fn run_list(cli: &ListArgs, options: DecodeOptions, quiet: bool) -> Result<()> {
    validate_inputs(&cli.inputs, false)?;
    let multiple = cli.inputs.len() > 1;
    let mut values = Vec::new();
    for input in &cli.inputs {
        let listing = DecodeInput::open(input, options, cli.max_output, quiet)?.inspect(cli.json)?;
        if cli.json { values.push(listing.to_json(input)); } else { listing.print(multiple.then_some(input)); }
    }
    if cli.json {
        let value = if values.len() == 1 { values.pop().unwrap() } else { Value::Array(values) };
        serde_json::to_writer_pretty(io::stdout().lock(), &value).map_err(|error| Error::Io(io::Error::other(error)))?;
        println!();
    }
    Ok(())
}

enum Listing { Bzip2Index(Index), Bzip2 { source_len: u64, layout: Bzip2Layout }, Gzip(gzip::Report), Lz4(lz4::Report), Zip(zip_extract::Report) }

impl Listing {
    fn print(&self, label: Option<&String>) {
        match self {
            Self::Bzip2Index(index) => print_bzip2_report(label, index.source_len, index.decoded_len, &index.streams, index.blocks.len()),
            Self::Bzip2 { source_len, layout } => print_bzip2_report(label, *source_len, layout.decoded_len, &layout.streams, layout.blocks.len()),
            Self::Gzip(report) => print_gzip_report(label, report), Self::Lz4(report) => print_lz4_report(label, report),
            Self::Zip(report) => print_zip_report(label, report)
        }
    }

    fn to_json(&self, input: &str) -> Value {
        match self {
            Self::Bzip2Index(index) => listing_json(input, "bzip2", index), Self::Bzip2 { .. } => unreachable!("JSON listing requires bzip2 index hash"),
            Self::Gzip(report) => listing_json(input, "gzip", report), Self::Lz4(report) => listing_json(input, "lz4", report),
            Self::Zip(report) => listing_json(input, "zip", report)
        }
    }
}

struct DecodeInput { source: Source, format: Format, options: DecodeOptions, max_output: Option<usize>, display: ProgressDisplay }

impl DecodeInput {
    fn open(input: &str, options: DecodeOptions, max_output: Option<usize>, quiet: bool) -> Result<Self> {
        let (source, label) = if input == "-" {
            let mut data = Vec::new();
            io::stdin().lock().read_to_end(&mut data)?;
            (Source::from_bytes(data), "stdin")
        } else { (Source::open(input)?, input) };
        let format = Format::detect(label, source.as_slice())?;
        let display = ProgressDisplay::new(label, source.as_slice().len() as u64, quiet);
        Ok(Self { source, format, options, max_output, display })
    }

    fn decode(&mut self, output: &mut impl OutputSink) -> Result<()> {
        let mut output = LimitedOutput::new(output, self.max_output);
        decode_stream_to_sink_with_progress(self.format, self.source.as_slice(), &mut output, self.options, |p| self.display.update(p))
    }

    fn extract(&mut self, destination: &Path, overwrite: bool) -> Result<()> {
        if self.format == Format::Zip {
            zip_extract::unpack(self.source.as_slice(), destination, overwrite, self.options, self.max_output, |p| self.display.update(p)).map(|_| ())
        } else { tar_extract::unpack(destination, overwrite, |writer| self.decode(writer)) }
    }

    fn test(&mut self) -> Result<()> {
        if self.format == Format::Zip {
            zip_extract::validate(self.source.as_slice(), self.options, self.max_output, |p| self.display.update(p)).map(|_| ())
        } else { self.decode(&mut WriterSink::new(io::sink())) }
    }

    fn index(&mut self) -> Result<Index> {
        if self.format != Format::Bzip2 { return Err(invalid("index is currently supported only for bzip2 inputs")); }
        let mut sink = LimitedOutput::new(io::sink(), self.max_output);
        decode_to_writer_with_progress(self.source.as_slice(), &mut sink, self.options, |p| self.display.update(p))
    }

    fn inspect(&mut self, include_hash: bool) -> Result<Listing> {
        if self.format == Format::Bzip2 && include_hash { return Ok(Listing::Bzip2Index(self.index()?)); }
        let data = self.source.as_slice();
        let mut sink = LimitedOutput::new(io::sink(), self.max_output);
        let progress = |p| self.display.update(p);
        Ok(match self.format {
            Format::Bzip2 => Listing::Bzip2 { source_len: data.len() as u64, layout: decode_layout_with_progress(data, &mut sink, self.options, progress)? },
            Format::Gzip => Listing::Gzip(gzip::decompress_to_writer_with_progress(data, &mut sink, self.options, progress)?),
            Format::Lz4 => Listing::Lz4(lz4::decompress_to_writer_with_progress(data, &mut sink, self.options, progress)?),
            Format::Zip => Listing::Zip(zip_extract::validate(data, self.options, self.max_output, progress)?),
        })
    }
}

enum LimitKind { Output, ZipEntry }

pub(crate) struct LimitedOutput<W> { inner: W, written: u64, limit: Option<u64>, kind: LimitKind }

impl<W> LimitedOutput<W> {
    fn new(inner: W, limit: Option<usize>) -> Self { Self { inner, written: 0, limit: limit.map(|n| n as u64), kind: LimitKind::Output } }

    pub(crate) fn zip_entry(inner: W, expected: u64) -> Self { Self { inner, written: 0, limit: Some(expected), kind: LimitKind::ZipEntry } }

    fn check(&self, count: usize) -> io::Result<()> {
        let Some(limit) = self.limit.filter(|&limit| self.written.saturating_add(count as u64) > limit) else { return Ok(()); };
        let msg = match self.kind {
            LimitKind::Output => format!("decoded output exceeds {}", format_bytes(limit)),
            LimitKind::ZipEntry => format!("ZIP entry exceeds its declared {limit}-byte size"),
        };
        Err(io::Error::new(ErrorKind::InvalidData, msg))
    }
}

impl<W: Write> Write for LimitedOutput<W> {
    fn write(&mut self, buffer: &[u8]) -> io::Result<usize> {
        self.check(buffer.len())?;
        let written = self.inner.write(buffer)?;
        self.written += written as u64;
        Ok(written)
    }

    fn flush(&mut self) -> io::Result<()> { self.inner.flush() }
}

impl<W: OutputSink> OutputSink for LimitedOutput<W> {
    fn write_borrowed(&mut self, buffer: &[u8]) -> io::Result<()> {
        self.check(buffer.len())?;
        self.inner.write_borrowed(buffer)?;
        self.written += buffer.len() as u64;
        Ok(())
    }

    fn write_owned_from(&mut self, buffer: Vec<u8>, start: usize) -> io::Result<()> {
        let length = buffer.get(start..).ok_or_else(|| io::Error::new(ErrorKind::InvalidInput, "owned chunk start exceeds its length"))?.len();
        self.check(length)?;
        self.inner.write_owned_from(buffer, start)?;
        self.written += length as u64;
        Ok(())
    }

    fn flush(&mut self) -> io::Result<()> { self.inner.flush() }

    fn is_cancelled(&self) -> bool { self.inner.is_cancelled() }
}

struct ProgressDisplay { stderr: io::Stderr, label: String, total: u64, started: Instant, last_draw: Instant, enabled: bool, drawn: bool }

impl ProgressDisplay {
    fn new(label: &str, total: u64, quiet: bool) -> Self {
        let now = Instant::now();
        Self { stderr: io::stderr(), label: label.into(), total, started: now, last_draw: now, enabled: !quiet && io::stderr().is_terminal(), drawn: false }
    }

    fn update(&mut self, progress: DecodeProgress) {
        let compressed = progress.compressed_bytes.min(self.total);
        let ratio = if compressed == 0 { 0.0 } else { progress.decoded_bytes as f64 / compressed as f64 };
        self.render(compressed, compressed, progress.decoded_bytes, progress.decoded_bytes, ratio);
    }

    fn update_encode(&mut self, progress: EncodeProgress) {
        let input = progress.input_bytes.min(self.total);
        let ratio = if progress.output_bytes == 0 { 0.0 } else { progress.input_bytes as f64 / progress.output_bytes as f64 };
        self.render(input, progress.input_bytes, progress.output_bytes, progress.input_bytes, ratio);
    }

    fn render(&mut self, completed: u64, left: u64, right: u64, throughput: u64, ratio: f64) {
        if !self.enabled { return; }
        let elapsed = self.started.elapsed();
        let finished = completed >= self.total;
        if (!self.drawn && elapsed < Duration::from_millis(200)) || (!finished && self.last_draw.elapsed() < Duration::from_millis(100)) { return; }
        let percent = if self.total == 0 { 100.0 } else { completed as f64 * 100.0 / self.total as f64 };
        let seconds = elapsed.as_secs_f64().max(0.001);
        let rate = throughput as f64 / seconds;
        let eta = if completed == 0 || finished { 0.0 } else { seconds * (self.total - completed) as f64 / completed as f64 };
        let _ = write!(
            self.stderr, "\r\x1b[2K{}: {:5.1}%  {} → {}  {}/s  {:.1}×  ETA {}", self.label, percent, format_bytes(left), format_bytes(right),
            format_bytes(rate as u64), ratio, format_duration(eta),
        );
        let _ = self.stderr.flush();
        self.last_draw = Instant::now();
        self.drawn = true;
    }
}

impl Drop for ProgressDisplay { fn drop(&mut self) { if self.drawn { let _ = writeln!(self.stderr); } } }

fn same_file(a: &Path, b: &Path) -> bool {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        matches!((fs::symlink_metadata(a), fs::symlink_metadata(b)), (Ok(ma), Ok(mb)) if ma.dev() == mb.dev() && ma.ino() == mb.ino())
    }
    #[cfg(not(unix))]
    { fs::canonicalize(a).ok().zip(fs::canonicalize(b).ok()).is_some_and(|(a, b)| a == b) }
}

/// Write the converted form of `input` with its modification time and permissions, then remove `input` if asked.
fn convert(input: &str, output: &Path, args: &WriteArgs, remove_input: bool, quiet: bool, write: impl FnOnce(&mut dyn Write) -> Result<()>) -> Result<()> {
    let source = (input != "-").then_some(Path::new(input));
    if let Some(source) = source && output != Path::new("-") && same_file(source, output) { return Err(invalid(format!("input and output are both {input}"))); }
    if write_output(output, source, args, quiet, write)? && remove_input && let Some(source) = source { fs::remove_file(source)?; }
    Ok(())
}

/// Write to stdout for `-`, or else to a file that appears only when it's complete, with the permissions and modification time of `source`. Returns false if it skipped an existing file.
fn write_output(path: &Path, source: Option<&Path>, args: &WriteArgs, quiet: bool, write: impl FnOnce(&mut dyn Write) -> Result<()>) -> Result<bool> {
    if path == Path::new("-") { write(&mut io::stdout().lock())?; return Ok(true); }
    if fs::symlink_metadata(path).is_ok() {
        if args.skip_existing { if !quiet { eprintln!("fbz: skipping existing {}", path.display()); } return Ok(false); }
        if !args.force {
            return Err(io::Error::new(ErrorKind::AlreadyExists, format!("{} already exists (use --force)", path.display())).into());
        }
    }
    let parent = path.parent().filter(|parent| !parent.as_os_str().is_empty()).unwrap_or(Path::new("."));
    let mut temporary = tempfile::Builder::new().make_in(parent, |path| File::create_new(path))?;
    let like = fs::metadata(source.unwrap_or(path)).ok().filter(fs::Metadata::is_file);
    // Permissions come before the data, so that nobody else can read a private file's output.
    if let Some(like) = &like { temporary.as_file().set_permissions(like.permissions())?; }
    write(&mut temporary)?;
    if source.is_some() && let Some(like) = like { temporary.as_file().set_modified(like.modified()?)?; }
    if args.force { temporary.persist(path) } else { temporary.persist_noclobber(path) }.map_err(|error| error.error)?;
    Ok(true)
}

fn is_tar_archive(input: &str) -> bool {
    let input = input.to_ascii_lowercase();
    [".tar.bz2", ".tar.bzip2", ".tbz", ".tbz2", ".tar.gz", ".tar.gzip", ".tgz", ".tar.lz4"].iter().any(|extension| input.ends_with(extension))
}

fn is_zip_archive(input: &str) -> bool { input.to_ascii_lowercase().ends_with(".zip") }

fn is_archive(input: &str) -> bool { is_tar_archive(input) || is_zip_archive(input) }

fn default_output(input: &Path) -> PathBuf {
    match input.extension().unwrap_or_default().to_string_lossy().to_ascii_lowercase().as_str() {
        "tbz" | "tbz2" | "tgz" => input.with_extension("tar"), _ if Format::from_path(input).is_some() => input.with_extension(""),
        _ => append_suffix(input.to_path_buf(), ".out")
    }
}

/// Print the lines that start every listing.
fn print_header(input: Option<&String>, format: Option<&str>, source_len: u64, decoded_len: u64) {
    if let Some(input) = input { println!("input\t{input}"); }
    if let Some(format) = format { println!("format\t{format}"); }
    println!("compressed_bytes\t{source_len}\ndecoded_bytes\t{decoded_len}");
}

fn print_bzip2_report(input: Option<&String>, source_len: u64, decoded_len: u64, streams: &[StreamIndex], blocks: usize) {
    print_header(input, None, source_len, decoded_len);
    println!("streams\t{}", streams.len());
    println!("blocks\t{blocks}");
    for (number, stream) in streams.iter().enumerate() {
        println!(
            "stream\t{number}\theader={}\tlevel={}\tblocks={}\tdecoded={}",
            stream.compressed_header_byte, stream.block_size_100k, stream.block_count, stream.decoded_len
        );
    }
}

fn print_gzip_report(input: Option<&String>, report: &gzip::Report) {
    print_header(input, Some("gzip"), report.source_len, report.decoded_len);
    println!("members\t{}", report.members.len());
    println!("blocks\t{}", report.blocks.len());
    println!("speculative_chunks\t{}", report.speculative_chunks);
    println!("fallback_chunks\t{}", report.fallback_chunks);
    let mut blocks = report.blocks.iter().peekable();
    for (number, member) in report.members.iter().enumerate() {
        let mut count = 0;
        while blocks.next_if(|b| b.member as usize == number).is_some() { count += 1; }
        let name = member.name.as_deref().map(String::from_utf8_lossy).unwrap_or_default();
        println!("member\t{number}\tblocks={}\tdecoded={}\tmtime={}\tos={}\tname={name}", count, member.decoded_len, member.mtime, member.operating_system);
    }
}

fn print_lz4_report(input: Option<&String>, report: &lz4::Report) {
    print_header(input, Some("lz4"), report.source_len, report.decoded_len);
    println!("frames\t{}", report.frames.len());
    println!("blocks\t{}", report.blocks.len());
    for (number, frame) in report.frames.iter().enumerate() {
        println!(
            "frame\t{number}\tmode={}\tblock_max={}\tblocks={}\tdecoded={}\tblock_checksums={}\tcontent_checksum={}", frame.block_mode.as_str(),
            frame.block_max_size, frame.block_count, frame.decoded_len, frame.block_checksums, frame.content_checksum,
        );
    }
}

fn print_zip_report(input: Option<&String>, report: &zip_extract::Report) {
    print_header(input, Some("zip"), report.source_len, report.decoded_len);
    println!("entries\t{}", report.entries.len());
    for (number, entry) in report.entries.iter().enumerate() {
        println!(
            "entry\t{number}\tmethod={}\tcompressed={}\tdecoded={}\tcrc={:08x}\tpath={}", entry.compression_method, entry.compressed_size, entry.decoded_size,
            entry.crc, entry.path.display(),
        );
    }
}

/// `report` as JSON, with its input, its format, and each item's position in its list.
fn listing_json(input: &str, format: &str, report: &impl Serialize) -> Value {
    let mut value = json!(report);
    for list in value.as_object_mut().unwrap().values_mut().filter_map(Value::as_array_mut) {
        for (number, item) in list.iter_mut().enumerate() { item["number"] = number.into(); }
    }
    value["input"] = input.into();
    value["format"] = format.into();
    value
}

fn format_bytes(bytes: u64) -> String {
    const UNITS: [&str; 5] = ["B", "KiB", "MiB", "GiB", "TiB"];
    let mut value = bytes as f64;
    let mut unit = 0;
    while value >= 1024.0 && unit + 1 < UNITS.len() {
        value /= 1024.0;
        unit += 1;
    }
    if unit == 0 { format!("{bytes} B") } else { format!("{value:.1} {}", UNITS[unit]) }
}

fn format_duration(seconds: f64) -> String {
    let seconds = seconds.max(0.0).round() as u64;
    if seconds >= 3600 { format!("{}h{:02}m", seconds / 3600, seconds / 60 % 60) }
    else if seconds >= 60 { format!("{}m{:02}s", seconds / 60, seconds % 60) }
    else { format!("{seconds}s") }
}

fn parse_size(value: &str) -> std::result::Result<usize, String> {
    let split = value.find(|character: char| !character.is_ascii_digit()).unwrap_or(value.len());
    let number: usize = value[..split].parse().map_err(|_| format!("invalid size {value:?}"))?;
    let multiplier = match value[split..].to_ascii_lowercase().as_str() {
        "" | "b" => 1, "k" | "kb" | "kib" => 1024, "m" | "mb" | "mib" => 1024 * 1024, "g" | "gb" | "gib" => 1024 * 1024 * 1024,
        "t" | "tb" | "tib" => 1024_usize.pow(4), _ => return Err(format!("invalid size suffix in {value:?}"))
    };
    number.checked_mul(multiplier).ok_or_else(|| format!("size {value:?} overflows this platform"))
}

fn invalid(message: impl Into<String>) -> Error { Error::InvalidConfiguration(message.into()) }

fn exit_status(error: &Error) -> u8 {
    match error { Error::Io(source) if source.kind() != ErrorKind::InvalidData => 1, Error::InvalidConfiguration(_) => 2, _ => 3 }
}
