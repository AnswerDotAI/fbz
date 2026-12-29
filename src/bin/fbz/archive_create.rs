use std::{collections::{BTreeSet, HashSet}, env, fs::{self, File, FileType}, io::{self, ErrorKind, Write}, path::{Component, Path, PathBuf}};

use clap::Args;
use fbz::{Error, Result, zip::PathInput};
use rgapi::{FindOptions, WalkOptions};

fn invalid(message: impl Into<String>) -> Error { Error::InvalidConfiguration(message.into()) }

#[derive(Clone, Copy)]
pub(super) struct SkipPolicy { pub skip: bool, pub quiet: bool }

impl SkipPolicy {
    pub(super) fn denied<T>(self, res: io::Result<T>, path: &Path) -> Result<Option<T>> {
        match res {
            Ok(value) => Ok(Some(value)),
            Err(err) if self.skip && err.kind() == ErrorKind::PermissionDenied => {
                if !self.quiet { eprintln!("fbz: skipping unreadable {}", path.display()); }
                Ok(None)
            }
            Err(err) => Err(err.into()),
        }
    }

    pub(super) fn unsupported(self, path: &Path) -> Result<()> {
        if !self.skip { return Err(invalid(format!("unsupported filesystem entry {}", path.display()))); }
        if !self.quiet { eprintln!("fbz: skipping unsupported {}", path.display()); }
        Ok(())
    }

    /// Handle a directory-walk error. When `skip` is set, permission errors return the skipped path.
    fn walk_err(self, err: rgapi::RgApiError) -> Result<Option<PathBuf>> {
        if err.is_permission_denied() && self.skip {
            if !self.quiet { eprintln!("fbz: skipping unreadable {err}"); }
            return Ok(err.path().map(Path::to_path_buf));
        }
        Err(if err.is_permission_denied() { io::Error::new(ErrorKind::PermissionDenied, err.to_string()).into() }
        else if err.is_skipped() { io::Error::other(err.to_string()).into() }
        else { invalid(err.to_string()) })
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
    if let (Some(parent), Some(name)) = (path.parent(), path.file_name()) && let Ok(parent) = parent.canonicalize() { return Ok(parent.join(name)); }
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

fn check_usable(path: &Path, kind: FileType, policy: SkipPolicy) -> Result<bool> {
    if !kind.is_file() && !kind.is_dir() && !kind.is_symlink() { policy.unsupported(path)?; return Ok(false); }
    if policy.skip && kind.is_file() {
        let Some(file) = policy.denied(open_regular(path), path)? else { return Ok(false) };
        if file.is_none() { policy.unsupported(path)?; return Ok(false); }
    }
    Ok(!policy.skip || !kind.is_symlink() || policy.denied(fs::read_link(path), path)?.is_some())
}

pub(super) fn select(inputs: &[String], filters: &Filters, output: &Path, policy: SkipPolicy) -> Result<Vec<PathInput>> {
    let filtered = !filters.include.is_empty() || !filters.extension.is_empty();
    let output = (output != Path::new("-")).then(|| entry_path(output)).transpose()?;
    let mut entries = Vec::new();
    let mut names = HashSet::new();
    let mut stripped = false;
    for input in inputs {
        if input == "-" { return Err(invalid("stdin cannot be used as an archive entry")); }
        let root = entry_path(Path::new(input))?;
        if output.as_ref() == Some(&root) { return Err(invalid(format!("input and output are both {}", root.display()))); }
        let Some(meta) = policy.denied(fs::symlink_metadata(&root), &root)? else { continue };
        if filters.strip_root && !meta.is_dir() { return Err(invalid(format!("--strip-root requires directory inputs: {input}"))); }
        let name = if filters.strip_root { PathBuf::new() } else { archive_name(Path::new(input))? };
        stripped |= name.as_os_str().is_empty();
        if !check_usable(&root, meta.file_type(), policy)? { continue; }
        let walk = WalkOptions { roots: vec![root.clone()], hidden: true, ignore: filters.ignore, includes: filters.include.clone(),
            excludes: filters.exclude.clone(), exts: filters.extension.clone(), ..Default::default() };
        let options = FindOptions { walk, dirs: true, special_files: true, ..Default::default() };
        let found = match rgapi::find_entries(&options) { Ok(found) => found, Err(err) => { policy.walk_err(err)?; continue; } };
        let (mut selected, mut denied) = (Vec::new(), HashSet::new());
        for item in found {
            match item {
                Ok(entry) if !meta.is_dir() => selected.push((PathBuf::new(), entry.path)),
                Ok(entry) if output.as_ref() != Some(&entry.path) && check_usable(&entry.path, entry.file_type, policy)? => {
                    selected.push((entry.rel, entry.path));
                }
                Ok(_) => {}
                Err(err) => { if let Some(path) = policy.walk_err(err)? { denied.insert(path); } }
            }
        }
        let mut paths = BTreeSet::new();
        // Keep an empty directory, unless a positive filter selects only its contents.
        if meta.is_dir() && !filtered && !denied.contains(&root) { paths.insert(PathBuf::new()); }
        for (rel, path) in selected { if !denied.contains(&path) { paths.extend(rel.ancestors().map(Path::to_path_buf)); } }
        for path in paths {
            // Joining an empty path would add a trailing slash.
            let join = |base: &Path| if path.as_os_str().is_empty() { base.to_path_buf() } else { base.join(&path) };
            let archive_path = join(&name);
            // A stripped root has no entry of its own.
            if archive_path.as_os_str().is_empty() { continue; }
            if !names.insert(archive_path.clone()) { return Err(invalid(format!("duplicate archive path {}", archive_path.display()))); }
            entries.push(PathInput { source: join(&root), archive_path });
        }
    }
    if entries.is_empty() && !policy.skip && (filtered || !stripped) { return Err(invalid("no archive entries matched the filters")); }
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
