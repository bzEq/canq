//! Shared in-memory file-table and overlay policy.
//!
//! Both kernels own different storage: RISC-V has fixed-size tmpfs slots with
//! persistence and memfd seals, while x86 layers a lazy arena over a static
//! initramfs.  The node metadata, path-directory rules, table updates and
//! file read/write/truncate arithmetic are shared here.

use crate::syscall::{
    Errno, EEXIST, EINVAL, EISDIR, ENOENT, ENOSPC, ENOTEMPTY, EPERM,
};

/// Kind of a node in a memory-backed file table.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MemKind {
    File,
    Dir,
    Link,
}

impl MemKind {
    pub const fn is_dir(self) -> bool {
        matches!(self, Self::Dir)
    }

    pub const fn mode(self) -> u32 {
        match self {
            Self::Dir => 0o040755,
            Self::Link => 0o120777,
            Self::File => 0o100644,
        }
    }
}

/// Shared metadata for one memory-backed directory/file entry.
#[derive(Clone, Copy)]
pub struct MemNode<const PATH_MAX: usize> {
    pub used: bool,
    pub kind: MemKind,
    pub path: [u8; PATH_MAX],
    pub path_len: usize,
    pub len: usize,
    pub inode: usize,
    pub links: usize,
}

impl<const PATH_MAX: usize> MemNode<PATH_MAX> {
    pub const EMPTY: Self = Self {
        used: false,
        kind: MemKind::File,
        path: [0; PATH_MAX],
        path_len: 0,
        len: 0,
        inode: 0,
        links: 0,
    };

    pub fn path(&self) -> &[u8] {
        &self.path[..self.path_len]
    }

    pub fn set_path(&mut self, path: &[u8]) -> Result<(), Errno> {
        if path.len() > PATH_MAX {
            return Err(EINVAL);
        }
        self.path = [0; PATH_MAX];
        self.path[..path.len()].copy_from_slice(path);
        self.path_len = path.len();
        Ok(())
    }

    pub fn clear_path(&mut self) {
        self.path = [0; PATH_MAX];
        self.path_len = 0;
    }
}

impl<const PATH_MAX: usize> Default for MemNode<PATH_MAX> {
    fn default() -> Self {
        Self::EMPTY
    }
}

/// Per-kernel table entry backed by `MemNode`.
pub trait MemEntry<const PATH_MAX: usize>: Copy {
    fn node(&self) -> &MemNode<PATH_MAX>;
    fn node_mut(&mut self) -> &mut MemNode<PATH_MAX>;

    /// Reset the whole adapter entry, including fields outside `MemNode`.
    fn clear_entry(&mut self);

    /// Initialize a hard-link entry from an existing source entry.
    fn copy_entry_from(&mut self, source: &Self);
}

/// Select the parent directory of `path`.  `root` is `b""` for mount-local
/// paths and `b"/"` for absolute paths.
pub fn parent_path<'a>(path: &'a [u8], root: &'a [u8]) -> Option<(&'a [u8], &'a [u8])> {
    if let Some(slash) = path.iter().rposition(|&byte| byte == b'/') {
        if slash + 1 == path.len() {
            return None;
        }
        let parent = if slash == 0 { root } else { &path[..slash] };
        Some((parent, &path[slash + 1..]))
    } else if root.is_empty() {
        if path.is_empty() {
            None
        } else {
            Some((root, path))
        }
    } else {
        None
    }
}

/// True when `path` is strictly below directory `dir`.
pub fn is_descendant(path: &[u8], dir: &[u8], root: &[u8]) -> bool {
    if path == dir {
        return false;
    }
    if dir == root {
        if root == b"/" {
            return path.len() > 1 && path.first() == Some(&b'/');
        }
        return !path.is_empty();
    }
    path.len() > dir.len() && path.starts_with(dir) && path[dir.len()] == b'/'
}

fn find_kind<const PATH_MAX: usize, T: MemEntry<PATH_MAX>>(
    entries: &[T],
    path: &[u8],
) -> Option<usize> {
    entries
        .iter()
        .position(|entry| entry.node().used && entry.node().path() == path)
}

pub fn find<const PATH_MAX: usize, T: MemEntry<PATH_MAX>>(
    entries: &[T],
    path: &[u8],
) -> Option<usize> {
    find_kind(entries, path)
}

pub fn is_dir<const PATH_MAX: usize, T: MemEntry<PATH_MAX>>(
    entries: &[T],
    root: &[u8],
    path: &[u8],
) -> bool {
    if path == root || (path.is_empty() && root.is_empty()) {
        return true;
    }
    if path.is_empty() {
        return false;
    }
    if let Some(index) = find(entries, path) {
        return entries[index].node().kind.is_dir();
    }
    entries.iter().any(|entry| {
        entry.node().used && is_descendant(entry.node().path(), path, root)
    })
}

pub fn first_free<const PATH_MAX: usize, T: MemEntry<PATH_MAX>>(
    entries: &[T],
) -> Option<usize> {
    entries.iter().position(|entry| !entry.node().used)
}

/// Insert a new directory/file/link entry after validating the path and its
/// parent directory.  Returns the allocated slot index.
pub fn insert_entry<const PATH_MAX: usize, T: MemEntry<PATH_MAX>>(
    entries: &mut [T],
    root: &[u8],
    path: &[u8],
    kind: MemKind,
    len: usize,
) -> Result<usize, Errno> {
    if path.is_empty() || path.len() > PATH_MAX || path == root {
        return Err(EINVAL);
    }
    if find(entries, path).is_some() {
        return Err(EEXIST);
    }
    let parent = parent_path(path, root).map(|(parent, _)| parent).ok_or(EINVAL)?;
    if !is_dir(entries, root, parent) {
        return Err(ENOENT);
    }
    let slot = first_free(entries).ok_or(ENOSPC)?;
    entries[slot].clear_entry();
    let node = entries[slot].node_mut();
    node.used = true;
    node.kind = kind;
    node.set_path(path)?;
    node.len = len;
    node.inode = slot;
    node.links = 1;
    Ok(slot)
}

/// Drop one name from the table, preserving data while hard links remain.
pub fn remove_entry<const PATH_MAX: usize, T: MemEntry<PATH_MAX>>(
    entries: &mut [T],
    index: usize,
) {
    if index >= entries.len() || !entries[index].node().used {
        return;
    }
    let inode = entries[index].node().inode;
    if inode == index {
        if entries[index].node().links > 1 {
            let node = entries[index].node_mut();
            node.links -= 1;
            node.clear_path();
            return;
        }
        entries[index].clear_entry();
        return;
    }
    entries[index].clear_entry();
    if inode < entries.len() && entries[inode].node().used {
        let links = entries[inode].node().links.saturating_sub(1);
        entries[inode].node_mut().links = links;
        if links == 0 {
            entries[inode].clear_entry();
        }
    }
}

/// Unlink a path; non-empty directories fail with `ENOTEMPTY`.
pub fn unlink_entry<const PATH_MAX: usize, T: MemEntry<PATH_MAX>>(
    entries: &mut [T],
    root: &[u8],
    path: &[u8],
) -> Result<(), Errno> {
    let index = find(entries, path).ok_or(ENOENT)?;
    if entries[index].node().kind.is_dir() {
        for (other_index, other) in entries.iter().enumerate() {
            if other_index != index
                && other.node().used
                && is_descendant(other.node().path(), path, root)
            {
                return Err(ENOTEMPTY);
            }
        }
    }
    remove_entry(entries, index);
    Ok(())
}

/// Rename a non-directory entry, replacing an existing non-directory target.
pub fn rename_entry<const PATH_MAX: usize, T: MemEntry<PATH_MAX>>(
    entries: &mut [T],
    root: &[u8],
    old: &[u8],
    new: &[u8],
) -> Result<(), Errno> {
    if old.is_empty() || new.is_empty() || old.len() > PATH_MAX || new.len() > PATH_MAX {
        return Err(EINVAL);
    }
    if old == new {
        return Ok(());
    }
    let src = find(entries, old).ok_or(ENOENT)?;
    if entries[src].node().kind.is_dir() {
        return Err(EINVAL);
    }
    let parent = parent_path(new, root).map(|(parent, _)| parent).ok_or(EINVAL)?;
    if !is_dir(entries, root, parent) {
        return Err(ENOENT);
    }
    if let Some(dst) = find(entries, new) {
        if entries[dst].node().kind.is_dir() {
            return Err(EISDIR);
        }
        if entries[dst].node().inode == entries[src].node().inode {
            return Ok(());
        }
        remove_entry(entries, dst);
    }
    entries[src].node_mut().set_path(new)?;
    Ok(())
}

/// Add a hard-link name for an existing non-directory entry.
pub fn link_entry<const PATH_MAX: usize, T: MemEntry<PATH_MAX>>(
    entries: &mut [T],
    root: &[u8],
    old: &[u8],
    new: &[u8],
) -> Result<(), Errno> {
    if old.is_empty() || new.is_empty() || old.len() > PATH_MAX || new.len() > PATH_MAX {
        return Err(EINVAL);
    }
    let src = find(entries, old).ok_or(ENOENT)?;
    if entries[src].node().kind.is_dir() {
        return Err(EPERM);
    }
    if find(entries, new).is_some() {
        return Err(EEXIST);
    }
    let parent = parent_path(new, root).map(|(parent, _)| parent).ok_or(EINVAL)?;
    if !is_dir(entries, root, parent) {
        return Err(ENOENT);
    }
    let slot = first_free(entries).ok_or(ENOSPC)?;
    let source = entries[src];
    let inode = source.node().inode;
    entries[slot].copy_entry_from(&source);
    let node = entries[slot].node_mut();
    node.used = true;
    node.set_path(new)?;
    node.inode = inode;
    node.links = 1;
    if inode < entries.len() && entries[inode].node().used {
        entries[inode].node_mut().links += 1;
    }
    Ok(())
}

/// Immediate child component of `dir` in `path`, supporting both `b""` and
/// `b"/"` roots.
pub fn immediate_child<'a>(path: &'a [u8], dir: &[u8], root: &[u8]) -> Option<&'a [u8]> {
    let rest = if dir == root {
        if root.is_empty() {
            path
        } else {
            path.strip_prefix(root)?.strip_prefix(b"/")?
        }
    } else if path.len() > dir.len() && path.starts_with(dir) && path[dir.len()] == b'/' {
        &path[dir.len() + 1..]
    } else {
        return None;
    };
    if rest.is_empty() {
        return None;
    }
    let end = rest
        .iter()
        .position(|&byte| byte == b'/')
        .unwrap_or(rest.len());
    if end == 0 {
        None
    } else {
        Some(&rest[..end])
    }
}

/// True when an earlier used entry already exposed `child` under `dir`.
pub fn child_seen_before<const PATH_MAX: usize, T: MemEntry<PATH_MAX>>(
    entries: &[T],
    root: &[u8],
    dir: &[u8],
    limit: usize,
    child: &[u8],
) -> bool {
    let limit = core::cmp::min(limit, entries.len());
    let mut index = 0;
    while index < limit {
        if entries[index].node().used
            && immediate_child(entries[index].node().path(), dir, root) == Some(child)
        {
            return true;
        }
        index += 1;
    }
    false
}

/// Read up to `dst.len()` bytes from a file with `len` bytes of visible data.
pub fn read_file(len: usize, data: &[u8], offset: usize, dst: &mut [u8]) -> usize {
    if offset >= len || offset >= data.len() {
        return 0;
    }
    let available = core::cmp::min(len - offset, data.len() - offset);
    let n = core::cmp::min(dst.len(), available);
    dst[..n].copy_from_slice(&data[offset..offset + n]);
    n
}

/// Whether a write past the backing capacity is rejected or clamped to the
/// remaining space.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Overflow {
    /// RISC-V tmpfs: a write that would pass the slot capacity is `ENOSPC`.
    Reject,
    /// x86 overlay: a write is truncated to the available slot capacity.
    Clamp,
}

/// Write `src` at `offset` (or append) into a file backed by `data`.
pub fn write_file<const PATH_MAX: usize>(
    node: &mut MemNode<PATH_MAX>,
    data: &mut [u8],
    offset: usize,
    src: &[u8],
    append: bool,
    overflow: Overflow,
) -> Result<usize, Errno> {
    let start = if append { node.len } else { offset };
    let n = match overflow {
        Overflow::Reject => {
            let end = start.checked_add(src.len()).ok_or(ENOSPC)?;
            if end > data.len() {
                return Err(ENOSPC);
            }
            src.len()
        }
        Overflow::Clamp => {
            if start >= data.len() {
                return Ok(0);
            }
            core::cmp::min(src.len(), data.len() - start)
        }
    };
    if start > node.len {
        data[node.len..start].fill(0);
    }
    data[start..start + n].copy_from_slice(&src[..n]);
    let end = start + n;
    if end > node.len {
        node.len = end;
    }
    Ok(n)
}

/// Resize a file-backed buffer, zero-filling both growth and freed space.
pub fn truncate_file<const PATH_MAX: usize>(
    node: &mut MemNode<PATH_MAX>,
    data: &mut [u8],
    new_len: usize,
) -> Result<(), Errno> {
    if new_len > data.len() {
        return Err(ENOSPC);
    }
    let old_len = node.len;
    if new_len > old_len {
        data[old_len..new_len].fill(0);
    } else if new_len < old_len {
        data[new_len..old_len].fill(0);
    }
    node.len = new_len;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[derive(Clone, Copy)]
    struct Entry {
        node: MemNode<32>,
        extra: u32,
    }

    impl Entry {
        const EMPTY: Self = Self {
            node: MemNode::EMPTY,
            extra: 0,
        };
    }

    impl MemEntry<32> for Entry {
        fn node(&self) -> &MemNode<32> {
            &self.node
        }

        fn node_mut(&mut self) -> &mut MemNode<32> {
            &mut self.node
        }

        fn clear_entry(&mut self) {
            *self = Self::EMPTY;
        }

        fn copy_entry_from(&mut self, source: &Self) {
            *self = *source;
        }
    }

    fn table() -> [Entry; 8] {
        [Entry::EMPTY; 8]
    }

    #[test]
    fn relative_and_absolute_paths_and_dirs() {
        let mut entries = table();
        let root = b"";
        assert_eq!(parent_path(b"tmp/a", root), Some((b"tmp".as_slice(), b"a".as_slice())));
        assert_eq!(parent_path(b"a", root), Some((root.as_slice(), b"a".as_slice())));
        assert_eq!(parent_path(b"", root), None);
        assert!(is_dir(&entries, root, root));

        let dir = insert_entry(&mut entries, root, b"tmp", MemKind::Dir, 0).unwrap();
        assert_eq!(entries[dir].node().kind, MemKind::Dir);
        assert!(is_dir(&entries, root, b"tmp"));
        assert!(!is_dir(&entries, root, b"tmp/a"));
        let file = insert_entry(&mut entries, root, b"tmp/a", MemKind::File, 0).unwrap();
        assert_eq!(entries[file].node().inode, file);
        assert_eq!(insert_entry(&mut entries, root, b"tmp/a", MemKind::File, 0), Err(EEXIST));
        assert_eq!(insert_entry(&mut entries, root, b"missing/a", MemKind::File, 0), Err(ENOENT));
        assert_eq!(find(&entries, b"tmp/a"), Some(file));
        assert_eq!(
            immediate_child(b"tmp/a/b", b"tmp", root),
            Some(b"a".as_slice())
        );
        assert!(child_seen_before(&entries, root, b"tmp", entries.len(), b"a"));

        let absolute = b"/";
        let mut entries = table();
        assert_eq!(parent_path(b"/tmp/x", absolute), Some((b"/tmp".as_slice(), b"x".as_slice())));
        assert_eq!(parent_path(b"/x", absolute), Some((b"/".as_slice(), b"x".as_slice())));
        assert_eq!(parent_path(b"x", absolute), None);
        assert!(is_dir(&entries, absolute, absolute));
        insert_entry(&mut entries, absolute, b"/tmp", MemKind::Dir, 0).unwrap();
        insert_entry(&mut entries, absolute, b"/tmp/x", MemKind::File, 0).unwrap();
        assert!(is_dir(&entries, absolute, b"/tmp"));
        assert_eq!(
            immediate_child(b"/tmp/x", b"/tmp", absolute),
            Some(b"x".as_slice())
        );
    }

    #[test]
    fn hard_links_unlink_and_rename() {
        let mut entries = table();
        let root = b"";
        insert_entry(&mut entries, root, b"dir", MemKind::Dir, 0).unwrap();
        let first = insert_entry(&mut entries, root, b"dir/a", MemKind::File, 3).unwrap();
        entries[first].node_mut().len = 3;
        link_entry(&mut entries, root, b"dir/a", b"dir/b").unwrap();
        let second = find(&entries, b"dir/b").unwrap();
        assert_eq!(entries[first].node().inode, entries[second].node().inode);
        assert_eq!(entries[first].node().links, 2);
        assert_eq!(link_entry(&mut entries, root, b"dir", b"dir/c"), Err(EPERM));
        assert_eq!(link_entry(&mut entries, root, b"dir/a", b"dir/b"), Err(EEXIST));

        assert_eq!(unlink_entry(&mut entries, root, b"dir/a"), Ok(()));
        assert_eq!(find(&entries, b"dir/a"), None);
        assert!(find(&entries, b"dir/b").is_some());
        assert_eq!(unlink_entry(&mut entries, root, b"dir"), Err(ENOTEMPTY));
        rename_entry(&mut entries, root, b"dir/b", b"dir/c").unwrap();
        assert_eq!(find(&entries, b"dir/b"), None);
        let moved = find(&entries, b"dir/c").unwrap();
        assert_eq!(entries[moved].node().inode, entries[first].node().inode);
        assert_eq!(rename_entry(&mut entries, root, b"dir", b"dir2"), Err(EINVAL));
        assert_eq!(unlink_entry(&mut entries, root, b"dir/c"), Ok(()));
        assert_eq!(entries[first].node().used, false);
        unlink_entry(&mut entries, root, b"dir").unwrap();
        assert_eq!(find_free(&entries), Some(0));
    }

    fn find_free(entries: &[Entry]) -> Option<usize> {
        first_free(entries)
    }

    #[test]
    fn data_read_write_and_truncate() {
        let mut data = [0u8; 8];
        let mut node = MemNode::<32>::EMPTY;
        node.used = true;
        node.kind = MemKind::File;
        assert_eq!(write_file(&mut node, &mut data, 2, b"ab", false, Overflow::Reject), Ok(2));
        assert_eq!(node.len, 4);
        assert_eq!(&data[..4], &[0, 0, b'a', b'b']);
        let mut out = [0u8; 8];
        assert_eq!(read_file(node.len, &data, 1, &mut out), 3);
        assert_eq!(&out[..3], &[0, b'a', b'b']);
        assert_eq!(write_file(&mut node, &mut data, 1, b"XX", false, Overflow::Clamp), Ok(2));
        assert_eq!(&data[..5], &[0, b'X', b'X', b'b', 0]);
        assert_eq!(write_file(&mut node, &mut data, 7, b"XYZ", false, Overflow::Reject), Err(ENOSPC));
        assert_eq!(write_file(&mut node, &mut data, 7, b"XYZ", false, Overflow::Clamp), Ok(1));
        assert_eq!(node.len, 8);
        assert_eq!(truncate_file(&mut node, &mut data, 3), Ok(()));
        assert_eq!(node.len, 3);
        assert_eq!(&data[3..8], &[0, 0, 0, 0, 0]);
        assert_eq!(truncate_file(&mut node, &mut data, 9), Err(ENOSPC));
        assert_eq!(write_file(&mut node, &mut data, 0, b"z", true, Overflow::Reject), Ok(1));
        assert_eq!(&data[..4], &[0, b'X', b'X', b'z']);
    }
}
