use std::{fs, io::Write};
use tar::{Builder, Header, HeaderMode};

use super::archive_create::{SkipPolicy, open_regular};
use fbz::{EncodeFormat, EncodeOptions, Encoder, Result, zip::PathInput};

fn append_entry<W: Write>(archive: &mut Builder<W>, input: &PathInput, policy: SkipPolicy) -> Result<()> {
    let Some(meta) = policy.denied(fs::symlink_metadata(&input.source), &input.source)? else { return Ok(()) };
    let kind = meta.file_type();
    if kind.is_file() {
        let Some(file) = policy.denied(open_regular(&input.source), &input.source)? else { return Ok(()) };
        let Some(mut file) = file else { return policy.unsupported(&input.source); };
        archive.append_file(&input.archive_path, &mut file)?;
    } else if kind.is_dir() { archive.append_dir(&input.archive_path, &input.source)?; }
    else if kind.is_symlink() {
        let Some(target) = policy.denied(fs::read_link(&input.source), &input.source)? else { return Ok(()) };
        let mut header = Header::new_gnu();
        header.set_metadata_in_mode(&meta, HeaderMode::Complete);
        header.set_size(0);
        archive.append_link(&mut header, &input.archive_path, target)?;
    } else { return policy.unsupported(&input.source); }
    Ok(())
}

pub(super) fn pack<W: Write + ?Sized>(codec: EncodeFormat, inputs: &[PathInput], output: &mut W, options: EncodeOptions, policy: SkipPolicy) -> Result<()> {
    let mut archive = Builder::new(Encoder::new(output, codec, options)?);
    archive.follow_symlinks(false);
    for input in inputs { append_entry(&mut archive, input, policy)?; }
    archive.into_inner()?.finish().map(drop)
}
