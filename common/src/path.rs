//! Lexical path normalization shared by both kernels.
//!
//! The VFS stores exact full paths, so callers must collapse repeated
//! slashes and resolve `.`/`..` before lookup.  This routine deliberately
//! does not follow symlinks; the callers handle that policy separately.

/// Normalize an absolute path into `out`, returning its length.
///
/// Returns `None` when the result does not fit.  An empty input normalizes
/// to `/`.
pub fn normalize(path: &[u8], out: &mut [u8]) -> Option<usize> {
    if out.is_empty() {
        return None;
    }
    out[0] = b'/';
    let mut len = 1usize;
    let mut i = 0usize;
    while i < path.len() {
        while i < path.len() && path[i] == b'/' {
            i += 1;
        }
        let start = i;
        while i < path.len() && path[i] != b'/' {
            i += 1;
        }
        let component = &path[start..i];
        if component.is_empty() || component == b"." {
            continue;
        }
        if component == b".." {
            while len > 1 && out[len - 1] != b'/' {
                len -= 1;
            }
            if len > 1 {
                len -= 1;
            }
            continue;
        }
        if len > 1 {
            if len == out.len() {
                return None;
            }
            out[len] = b'/';
            len += 1;
        }
        if len + component.len() > out.len() {
            return None;
        }
        out[len..len + component.len()].copy_from_slice(component);
        len += component.len();
    }
    Some(len)
}

#[cfg(test)]
mod tests {
    use super::normalize;

    fn check(input: &[u8], expected: &[u8]) {
        let mut out = [0u8; 256];
        let len = normalize(input, &mut out).expect("normalize");
        assert_eq!(&out[..len], expected);
    }

    #[test]
    fn dot_components() {
        check(b"/", b"/");
        check(b"/.", b"/");
        check(b"/..", b"/");
        check(b"/a/../b", b"/b");
        check(b"/a/./b", b"/a/b");
        check(b"//tmp//./home/../Desktop/", b"/tmp/Desktop");
    }
}
