use std::{fs, io::Write, path::Path};
use tar::{Builder, Header, HeaderMode};

use super::{CompressionFormat, archive_create::{open_regular, skip_denied}};
use fbz::{Bzip2Encoder, EncodeOptions, Error, Result, gzip, lz4, zip::PathInput};

fn unsupported(path: &Path) -> Error { Error::InvalidConfiguration(format!("unsupported filesystem entry {}", path.display())) }

fn append_entry<W: Write>(archive: &mut Builder<W>, input: &PathInput, skip: bool, quiet: bool) -> Result<()> {
    let Some(meta) = skip_denied(fs::symlink_metadata(&input.source), &input.source, skip, quiet)? else { return Ok(()) };
    let kind = meta.file_type();
    if kind.is_file() {
        let Some(file) = skip_denied(open_regular(&input.source), &input.source, skip, quiet)? else { return Ok(()) };
        let Some(mut file) = file else {
            if skip { if !quiet { eprintln!("fbz: skipping unsupported {}", input.source.display()); } return Ok(()); }
            return Err(unsupported(&input.source));
        };
        archive.append_file(&input.archive_path, &mut file)?;
    } else if kind.is_dir() { archive.append_dir(&input.archive_path, &input.source)?; }
    else if kind.is_symlink() {
        let Some(target) = skip_denied(fs::read_link(&input.source), &input.source, skip, quiet)? else { return Ok(()) };
        let mut header = Header::new_gnu();
        header.set_metadata_in_mode(&meta, HeaderMode::Complete);
        header.set_size(0);
        archive.append_link(&mut header, &input.archive_path, target)?;
    } else if skip { if !quiet { eprintln!("fbz: skipping unsupported {}", input.source.display()); } }
    else { return Err(unsupported(&input.source)); }
    Ok(())
}

fn append_inputs<W: Write>(inputs: &[PathInput], encoder: W, skip_unreadable: bool, quiet: bool) -> Result<W> {
    let mut archive = Builder::new(encoder);
    archive.follow_symlinks(false);
    for input in inputs { append_entry(&mut archive, input, skip_unreadable, quiet)?; }
    archive.into_inner().map_err(Error::from)
}

pub(super) fn pack<W: Write + ?Sized>(
    format: CompressionFormat, inputs: &[PathInput], output: &mut W, options: EncodeOptions, skip_unreadable: bool, quiet: bool) -> Result<()> {
    match format {
        CompressionFormat::TarGzip => append_inputs(inputs, gzip::Encoder::new(output, options)?, skip_unreadable, quiet)?.finish().map(|_| ()),
        CompressionFormat::TarLz4 => append_inputs(inputs, lz4::Encoder::new(output, options)?, skip_unreadable, quiet)?.finish().map(|_| ()),
        CompressionFormat::TarBzip2 => append_inputs(inputs, Bzip2Encoder::new(output, options)?, skip_unreadable, quiet)?.finish().map(|_| ()),
        _ => unreachable!(),
    }
}
