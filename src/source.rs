use std::{fs, io, path::Path, sync::Arc};

#[cfg(feature = "mmap")] use {memmap2::MmapOptions, std::io::Read};

#[derive(Clone)]
pub struct Source(Arc<dyn AsRef<[u8]> + Send + Sync>);

impl Source {
    pub fn from_bytes(data: Vec<u8>) -> Self { Self::from_shared(data) }

    pub fn from_shared(data: impl AsRef<[u8]> + Send + Sync + 'static) -> Self { Self(Arc::new(data)) }

    pub fn open(path: impl AsRef<Path>) -> io::Result<Self> {
        #[cfg(feature = "mmap")]
        {
            let mut file = fs::File::open(path)?;
            let meta = file.metadata()?;
            if !meta.is_file() {
                let mut data = Vec::new();
                file.read_to_end(&mut data)?;
                return Ok(Self::from_bytes(data));
            }
            if meta.len() == 0 { return Ok(Self::from_bytes(Vec::new())); }
            // SAFETY: the read-only mapping owns no borrowed file state and `Mmap`
            // keeps the mapping alive until the last cloned `Source` is dropped.
            let mmap = unsafe { MmapOptions::new().map(&file)? };
            Ok(Self::from_shared(mmap))
        }
        #[cfg(not(feature = "mmap"))]
        { Ok(Self::from_bytes(fs::read(path)?)) }
    }

    pub fn as_slice(&self) -> &[u8] { (*self.0).as_ref() }

    pub fn len(&self) -> usize { self.as_slice().len() }

    pub fn is_empty(&self) -> bool { self.as_slice().is_empty() }
}

impl AsRef<[u8]> for Source { fn as_ref(&self) -> &[u8] { self.as_slice() } }
