//! Fixed-capacity byte ring for pipes and AF_UNIX socket endpoints.
//!
//! The ring stores bytes in a fixed array with wrapping read/write cursors.
//! It owns only the byte movement; allocation, reference counts and readiness
//! policy stay with each kernel's IPC object table.

#[derive(Clone, Copy)]
pub struct ByteRing<const N: usize> {
    buf: [u8; N],
    read: usize,
    write: usize,
    len: usize,
}

impl<const N: usize> ByteRing<N> {
    pub const fn new() -> Self {
        Self {
            buf: [0; N],
            read: 0,
            write: 0,
            len: 0,
        }
    }

    pub const fn capacity(&self) -> usize {
        N
    }

    pub const fn len(&self) -> usize {
        self.len
    }

    pub const fn is_empty(&self) -> bool {
        self.len == 0
    }

    pub const fn free(&self) -> usize {
        N - self.len
    }

    pub fn clear(&mut self) {
        self.read = 0;
        self.write = 0;
        self.len = 0;
    }

    /// Remove and copy up to `dst.len()` buffered bytes.
    pub fn read(&mut self, dst: &mut [u8]) -> usize {
        let n = core::cmp::min(dst.len(), self.len);
        let mut done = 0;
        while done < n {
            dst[done] = self.buf[self.read];
            self.read = (self.read + 1) % N;
            done += 1;
        }
        self.len -= n;
        n
    }

    /// Append up to `self.free()` bytes from `src`.
    pub fn write(&mut self, src: &[u8]) -> usize {
        let n = core::cmp::min(src.len(), self.free());
        let mut done = 0;
        while done < n {
            self.buf[self.write] = src[done];
            self.write = (self.write + 1) % N;
            done += 1;
        }
        self.len += n;
        n
    }
}

impl<const N: usize> Default for ByteRing<N> {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wraps_and_reports_capacity() {
        let mut ring = ByteRing::<8>::new();
        assert!(ring.is_empty());
        assert_eq!(ring.capacity(), 8);
        assert_eq!(ring.free(), 8);
        assert_eq!(ring.write(b"abcdef"), 6);
        assert_eq!(ring.len(), 6);
        assert_eq!(ring.free(), 2);

        let mut first = [0u8; 4];
        assert_eq!(ring.read(&mut first), 4);
        assert_eq!(&first, b"abcd");
        assert_eq!(ring.write(b"WXYZ"), 4);
        assert_eq!(ring.len(), 6);
        assert_eq!(ring.write(b"more"), 2);

        let mut all = [0u8; 8];
        assert_eq!(ring.read(&mut all), 8);
        assert_eq!(&all, b"efWXYZmo");
        assert!(ring.is_empty());
        ring.clear();
        assert_eq!(ring.free(), 8);
    }

    #[test]
    fn supports_short_receive_and_clear() {
        let mut ring = ByteRing::<4>::new();
        assert_eq!(ring.write(b"12"), 2);
        let mut out = [0u8; 8];
        assert_eq!(ring.read(&mut out), 2);
        assert_eq!(&out[..2], b"12");
        assert_eq!(ring.read(&mut out), 0);
        assert_eq!(ring.write(b"abcd"), 4);
        ring.clear();
        assert_eq!(ring.write(b"xy"), 2);
        let mut tail = [0u8; 2];
        assert_eq!(ring.read(&mut tail), 2);
        assert_eq!(&tail, b"xy");
    }
}
