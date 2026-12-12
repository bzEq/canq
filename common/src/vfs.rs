//! Architecture-independent VFS path resolution.
//!
//! The filesystem supplies exact-path lookup and node predicates; this module
//! walks path components, follows symlinks, bounds the expansion depth and
//! reports the canonical path.  Mount tables, directory indexes and file data
//! stay with the filesystem.

use crate::path;

pub const MAX_PATH: usize = 256;
pub const MAX_SYMLINK_DEPTH: usize = 8;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum ResolveError {
    NotFound,
    NotDir,
    Loop,
    NameTooLong,
}

pub trait PathOps {
    type Node: Copy;

    /// Look up an absolute, lexically-normalized path.
    fn lookup_exact(&self, path: &[u8]) -> Option<Self::Node>;
    fn is_dir(&self, node: Self::Node) -> bool;
    fn is_symlink(&self, node: Self::Node) -> bool;
    /// Read a symlink target into `out`, returning its length.
    fn readlink(&self, node: Self::Node, out: &mut [u8; MAX_PATH]) -> Option<usize>;

    /// Trees with fabricated links (the synthetic sysfs shape) are resolved
    /// lexically instead of following their targets.
    fn lexical_only(&self, _path: &[u8]) -> bool {
        false
    }
}

/// Resolve `path` and write its canonical form to `canon`.
///
/// `follow` controls only a trailing symlink; intermediate symlinks are
/// always expanded.  The returned length is the canonical path length.
pub fn resolve<O: PathOps>(
    ops: &O,
    path: &[u8],
    follow: bool,
    canon: &mut [u8; MAX_PATH],
) -> Result<(O::Node, usize), ResolveError> {
    let mut buf = [0u8; MAX_PATH];
    let mut len = path::normalize(path, &mut buf).ok_or(ResolveError::NameTooLong)?;

    if ops.lexical_only(&buf[..len]) {
        let node = ops
            .lookup_exact(&buf[..len])
            .ok_or(ResolveError::NotFound)?;
        canon[..len].copy_from_slice(&buf[..len]);
        return Ok((node, len));
    }
    if len == 1 {
        let node = ops.lookup_exact(b"/").ok_or(ResolveError::NotFound)?;
        canon[0] = b'/';
        return Ok((node, 1));
    }

    let mut depth = 0usize;
    loop {
        let mut i = 1usize;
        let mut last = None;
        let mut restarted = false;

        while i <= len {
            let start = i;
            while i < len && buf[i] != b'/' {
                i += 1;
            }
            let end = i;
            if end == start {
                i += 1;
                continue;
            }

            let node = ops
                .lookup_exact(&buf[..end])
                .ok_or(ResolveError::NotFound)?;
            if ops.is_symlink(node) {
                if end == len && !follow {
                    canon[..len].copy_from_slice(&buf[..len]);
                    return Ok((node, len));
                }

                let mut target = [0u8; MAX_PATH];
                let target_len = ops
                    .readlink(node, &mut target)
                    .ok_or(ResolveError::NotFound)?;
                if target_len > MAX_PATH {
                    return Err(ResolveError::NameTooLong);
                }

                let mut joined = [0u8; MAX_PATH];
                let parent_len = if start <= 1 { 1 } else { start - 1 };
                joined[..parent_len].copy_from_slice(&buf[..parent_len]);
                let mut j = parent_len;
                if joined[j - 1] != b'/' {
                    joined[j] = b'/';
                    j += 1;
                }
                if target_len != 0 && target[0] == b'/' {
                    j = 0;
                }
                if j + target_len > joined.len() {
                    return Err(ResolveError::NameTooLong);
                }
                joined[j..j + target_len].copy_from_slice(&target[..target_len]);
                j += target_len;

                let rest = &buf[end..len];
                if j + rest.len() > joined.len() {
                    return Err(ResolveError::NameTooLong);
                }
                joined[j..j + rest.len()].copy_from_slice(rest);
                len = path::normalize(&joined[..j + rest.len()], &mut buf)
                    .ok_or(ResolveError::NameTooLong)?;

                depth += 1;
                if depth > MAX_SYMLINK_DEPTH {
                    return Err(ResolveError::Loop);
                }
                restarted = true;
                break;
            }

            if end < len && !ops.is_dir(node) {
                return Err(ResolveError::NotDir);
            }
            last = Some(node);
            if end == len {
                canon[..len].copy_from_slice(&buf[..len]);
                return Ok((node, len));
            }
            i = end + 1;
        }

        if restarted {
            continue;
        }
        if let Some(node) = last {
            canon[..len].copy_from_slice(&buf[..len]);
            return Ok((node, len));
        }
        return Err(ResolveError::NotFound);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    enum Node {
        Dir,
        File,
        Link(&'static [u8]),
    }

    struct Mock;

    impl PathOps for Mock {
        type Node = Node;

        fn lookup_exact(&self, path: &[u8]) -> Option<Node> {
            match path {
                b"/" | b"/a" | b"/a/b" => Some(Node::Dir),
                b"/a/b/file" => Some(Node::File),
                b"/link" => Some(Node::Link(b"/a")),
                b"/filelink" => Some(Node::Link(b"/a/b/file")),
                b"/dangling" => Some(Node::Link(b"missing")),
                b"/loop" => Some(Node::Link(b"/loop")),
                _ => None,
            }
        }

        fn is_dir(&self, node: Node) -> bool {
            node == Node::Dir
        }

        fn is_symlink(&self, node: Node) -> bool {
            matches!(node, Node::Link(_))
        }

        fn readlink(&self, node: Node, out: &mut [u8; MAX_PATH]) -> Option<usize> {
            let Node::Link(target) = node else {
                return None;
            };
            out[..target.len()].copy_from_slice(target);
            Some(target.len())
        }
    }

    fn check(path: &[u8], follow: bool, expected: Node, canonical: &[u8]) {
        let mut canon = [0u8; MAX_PATH];
        let (node, len) = resolve(&Mock, path, follow, &mut canon).unwrap();
        assert_eq!(node, expected);
        assert_eq!(&canon[..len], canonical);
    }

    #[test]
    fn walks_components_and_normalizes() {
        check(b"/a/b/file", true, Node::File, b"/a/b/file");
        check(b"/a/./b/../b/file", true, Node::File, b"/a/b/file");
        check(b"//a///b/file", true, Node::File, b"/a/b/file");
        check(b"/", true, Node::Dir, b"/");
    }

    #[test]
    fn follows_intermediate_and_final_links() {
        check(b"/link/b/file", true, Node::File, b"/a/b/file");
        check(b"/filelink", true, Node::File, b"/a/b/file");
        check(b"/filelink", false, Node::Link(b"/a/b/file"), b"/filelink");
    }

    #[test]
    fn rejects_missing_files_loops_and_non_dirs() {
        let mut canon = [0u8; MAX_PATH];
        assert_eq!(
            resolve(&Mock, b"/dangling", true, &mut canon),
            Err(ResolveError::NotFound)
        );
        assert_eq!(
            resolve(&Mock, b"/loop", true, &mut canon),
            Err(ResolveError::Loop)
        );
        assert_eq!(
            resolve(&Mock, b"/a/b/file/child", true, &mut canon),
            Err(ResolveError::NotDir)
        );
    }
}
