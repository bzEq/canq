//! Minimal read-only file lookup for the first user-space images.
//!
//! This is deliberately a small backend behind a path lookup API.  It is not
//! a complete VFS yet; a later cpio/initramfs backend can replace `lookup`
//! without changing the exec path.

/// The freestanding test/init program embedded by `build.rs`.
pub static USER_ELF: &[u8] = include_bytes!(env!("USER_ELF"));

/// Resolve a path to an embedded image.
pub fn lookup(path: &[u8]) -> Option<&'static [u8]> {
    match path {
        b"/bin/canq-user" | b"/bin/init" => Some(USER_ELF),
        _ => None,
    }
}
