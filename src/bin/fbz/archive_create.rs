use std::{collections::{BTreeSet, HashSet}, env, fs::{self, File, FileType}, io::{self, ErrorKind, Write}, path::{Component, Path, PathBuf}};

use clap::Args;
use fbz::{Error, Result, zip::PathInput};
use rgapi::{FindOptions, WalkOptions};

fn invalid(message: impl Into<String>) -> Error { Error::InvalidConfiguration(message.into()) }

pub(super) fn skip_denied<T>(res: io::Result<T>, path: &Path, skip: bool, quiet: bool) -> Result<Option<T>> {
    match res {
        Ok(value) => Ok(Some(value)),
        Err(err) if skip && err.kind() == ErrorKind::PermissionDenied => { if !quiet { eprintln!("fbz: skipping unreadable {}", path.display()); } Ok(None) }
        Err(err) => Err(err.into()),
    }
}

#[derive(Args)]
#[group(multiple = true)]
#[command(next_help_heading = "Archive selection")]
pub(super) struct Filters {
    /// Respect .gitignore, .ignore, and .rgignore rules; hidden files remain included.
    #[arg(short = 'i', long)] ignore: bool,
    /// Exclude matching names or root-relative paths, pruning directory subtrees; repeatable.
    #[arg(short = 'E', long, value_name = "GLOB")] exclude: Vec<String>,
    /// Include matching names or root-relative paths; repeatable. Excludes always win.
    #[arg(long, value_name = "GLOB")] include: Vec<String>,
    /// Select extensions (e.g. py); repeatable. Must also match any --include filter.
    #[arg(short = 'e', long, value_name = "EXT")] extension: Vec<String>,
    /// Archive directory contents directly without a leading wrapper directory.
    #[arg(long)] strip_root: bool,
    /// Skip unreadable entries and unsupported special files; allow an empty archive.
    #[arg(long)] pub skip_unreadable: bool,
    /// Print selected archive entry names and a summary without writing an archive.
    #[arg(short = 'n', long)] pub dry_run: bool,
}

impl Filters {
    pub fn is_set(&self) -> bool {
        self.ignore || self.dry_run || self.strip_root || self.skip_unreadable || !self.exclude.is_empty() || !self.include.is_empty()
            || !self.extension.is_empty()
    }
}

// Resolve parent aliases for output exclusion, but never dereference an entry's own symlink.
fn entry_path(path: &Path) -> io::Result<PathBuf> {
    let path = std::path::absolute(path)?;
    if let (Some(parent), Some(name)) = (path.parent(), path.file_name()) { if let Ok(parent) = parent.canonicalize() { return Ok(parent.join(name)); } }
    Ok(path)
}

pub(super) fn open_regular(path: &Path) -> io::Result<Option<File>> {
    let mut opts = fs::OpenOptions::new();
    opts.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
    }
    match opts.open(path) {
        Ok(file) => Ok(file.metadata()?.file_type().is_file().then_some(file)), #[cfg(unix)] Err(err) if err.raw_os_error() == Some(libc::ELOOP) => Ok(None),
        Err(err) => Err(err)
    }
}

fn usable_kind(path: &Path, skip: bool, quiet: bool, log_dir: bool) -> Result<Option<FileType>> {
    let Some(meta) = skip_denied(fs::symlink_metadata(path), path, skip, quiet)? else { return Ok(None) };
    let kind = meta.file_type();
    if !kind.is_file() && !kind.is_dir() && !kind.is_symlink() {
        if skip { if !quiet { eprintln!("fbz: skipping unsupported {}", path.display()); } return Ok(None); }
        return Err(invalid(format!("unsupported filesystem entry {}", path.display())));
    }
    if skip && kind.is_file() && skip_denied(open_regular(path), path, true, quiet)?.flatten().is_none() { return Ok(None); }
    if skip && kind.is_dir() && skip_denied(fs::read_dir(path), path, true, quiet || !log_dir)?.is_none() { return Ok(None); }
    Ok(Some(kind))
}

pub(super) fn select(inputs: &[String], filters: &Filters, output: &Path, quiet: bool) -> Result<Vec<PathInput>> {
    let output = (output != Path::new("-")).then(|| entry_path(output)).transpose()?;
    let mut entries = Vec::new();
    let mut names = HashSet::new();
    let mut stripped = false;
    for input in inputs {
        if input == "-" { return Err(invalid("stdin cannot be used as an archive entry")); }
        let source = entry_path(Path::new(input))?;
        if output.as_ref() == Some(&source) { return Err(invalid(format!("input and output are both {}", source.display()))); }
        let Some(root_meta) = skip_denied(fs::symlink_metadata(&source), &source, filters.skip_unreadable, quiet)? else { continue };
        let directory = root_meta.file_type().is_dir();
        let name = if filters.strip_root {
            if !directory { return Err(invalid(format!("--strip-root requires directory inputs: {}", Path::new(input).display()))); }
            PathBuf::new()
        } else { archive_name(Path::new(input))? };
        stripped |= directory && name.as_os_str().is_empty();
        if usable_kind(&source, filters.skip_unreadable, quiet, true)?.is_none() { continue; }
        let walk = WalkOptions { roots: vec![source.clone()], hidden: true, ignore: filters.ignore, includes: filters.include.clone(),
            excludes: filters.exclude.clone(), exts: filters.extension.iter().map(|ext| format!("*.{}", ext.trim_start_matches('.'))).collect(),
            ..Default::default() };
        let opts = FindOptions { walk, dirs: true, special_files: true, ..Default::default() };
        let mut paths = BTreeSet::new();
        let iter = match rgapi::find_iter(&opts) {
            Ok(iter) => iter,
            Err(err) if filters.skip_unreadable && err.is_permission_denied() => { if !quiet { eprintln!("fbz: skipping unreadable {err}"); } continue; }
            Err(err) if err.is_permission_denied() => return Err(io::Error::new(ErrorKind::PermissionDenied, err.to_string()).into()),
            Err(err) => return Err(invalid(err.to_string())),
        };
        for path in iter {
            let path = match path {
                Ok(path) => path,
                Err(err) if filters.skip_unreadable && err.is_permission_denied() => { if !quiet { eprintln!("fbz: skipping unreadable {err}"); } continue; }
                Err(err) => return Err(invalid(err.to_string())),
            };
            if directory {
                let full = source.join(&path);
                if output.as_ref() == Some(&full) { continue; }
                if usable_kind(&full, filters.skip_unreadable, quiet, false)?.is_none() { continue; }
                paths.extend(path.ancestors().filter(|p| !name.as_os_str().is_empty() || !p.as_os_str().is_empty()).map(Path::to_path_buf));
            } else { paths.insert(PathBuf::new()); }
        }
        // Keep empty input directories unless stripping the root or a positive filter selects only contents.
        if directory && !name.as_os_str().is_empty() && filters.include.is_empty() && filters.extension.is_empty() { paths.insert(PathBuf::new()); }
        for path in paths {
            let (source, archive_path) = if path.as_os_str().is_empty() { (source.clone(), name.clone()) } else { (source.join(&path), name.join(&path)) };
            if !names.insert(archive_path.clone()) { return Err(invalid(format!("duplicate archive path {}", archive_path.display()))); }
            entries.push(PathInput { source, archive_path });
        }
    }
    let allow_empty = filters.skip_unreadable || (stripped && filters.include.is_empty() && filters.extension.is_empty());
    if entries.is_empty() && !allow_empty { return Err(invalid("no archive entries matched the filters")); }
    Ok(entries)
}

pub(super) fn preview(entries: &[PathInput], output: &Path, quiet: bool) -> Result<()> {
    let mut stdout = io::stdout().lock();
    for entry in entries {
        let suffix = if fs::symlink_metadata(&entry.source)?.is_dir() { "/" } else { "" };
        writeln!(stdout, "{}{suffix}", entry.archive_path.display())?;
    }
    if !quiet { eprintln!("{} entries would be archived to {}", entries.len(), output.display()); }
    Ok(())
}

pub(super) fn archive_name(path: &Path) -> Result<PathBuf> {
    let relative = if path.is_absolute() {
        let current = env::current_dir()?;
        path.strip_prefix(&current).ok().filter(|p| !p.as_os_str().is_empty()).map(Path::to_path_buf).or_else(|| path.file_name().map(PathBuf::from))
    } else { Some(path.to_path_buf()) }.ok_or_else(|| invalid(format!("cannot derive an archive name for {}", path.display())))?;
    let mut clean = PathBuf::new();
    let mut saw_cur = false;
    for component in relative.components() {
        match component {
            Component::Normal(name) => clean.push(name),
            Component::CurDir => saw_cur = true,
            Component::ParentDir | Component::RootDir | Component::Prefix(_) => {
                return Err(invalid(format!("refusing unsafe archive input name {}", relative.display())));
            }
        }
    }
    if clean.as_os_str().is_empty() && !saw_cur { return Err(invalid(format!("cannot derive an archive name for {}", path.display()))); }
    Ok(clean)
}
