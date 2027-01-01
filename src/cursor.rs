//! Bounds-checked little-endian reads for container headers.

pub(crate) struct Cursor<'a> { pub data: &'a [u8], pub position: usize }

impl<'a> Cursor<'a> {
    pub fn rest(&self) -> &'a [u8] { self.data.get(self.position..).unwrap_or_default() }

    /// Take the next `count` bytes. If fewer remain, return None without moving.
    pub fn bytes(&mut self, count: usize) -> Option<&'a [u8]> {
        let bytes = self.rest().get(..count)?;
        self.position += count;
        Some(bytes)
    }

    pub fn array<const N: usize>(&mut self) -> Option<[u8; N]> { self.bytes(N)?.try_into().ok() }

    pub fn u8(&mut self) -> Option<u8> { self.array().map(|[byte]| byte) }

    pub fn u16(&mut self) -> Option<u16> { self.array().map(u16::from_le_bytes) }

    pub fn u32(&mut self) -> Option<u32> { self.array().map(u32::from_le_bytes) }

    pub fn u64(&mut self) -> Option<u64> { self.array().map(u64::from_le_bytes) }
}
