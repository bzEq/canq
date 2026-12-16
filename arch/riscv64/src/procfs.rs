//! `/proc` pseudo-files: system information and per-process status.
//!
//! The filesystem is generated on demand; there is no inode cache.  Reads are
//! short, so each file formats into a small stack buffer and then copies the
//! requested range.  Directory entries expose numeric pids plus the static
//! files BusyBox and ordinary shell scripts expect.

use core::sync::atomic::Ordering;

use crate::sched::{self, current_task, Task};

const ENOENT: isize = -2;
const ENAMETOOLONG: isize = -36;

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum File {
    Version,
    CpuInfo,
    MemInfo,
    SlabInfo,
    Mounts,
    Stat,
    Uptime,
    PidStat(u32),
    PidCmdline(u32),
    PidStatus(u32),
    PidComm(u32),
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Link {
    SelfPid,
    Exe(u32),
    Cwd(u32),
    Fd(u32, usize),
}

#[derive(Clone, Copy)]
pub enum Node {
    File(File),
    Link(Link),
    Dir,
}

const STATIC: [(&[u8], File); 7] = [
    (b"version", File::Version),
    (b"cpuinfo", File::CpuInfo),
    (b"meminfo", File::MemInfo),
    (b"slabinfo", File::SlabInfo),
    (b"mounts", File::Mounts),
    (b"stat", File::Stat),
    (b"uptime", File::Uptime),
];

fn static_file(name: &[u8]) -> Option<File> {
    let mut i = 0;
    while i < STATIC.len() {
        if STATIC[i].0 == name {
            return Some(STATIC[i].1);
        }
        i += 1;
    }
    None
}

fn split(rel: &[u8]) -> (&[u8], &[u8]) {
    let rel = rel.strip_prefix(b"/").unwrap_or(rel);
    match rel.iter().position(|&byte| byte == b'/') {
        Some(pos) => (&rel[..pos], &rel[pos + 1..]),
        None => (rel, b""),
    }
}

fn parse_u32(bytes: &[u8]) -> Option<u32> {
    if bytes.is_empty() {
        return None;
    }
    let mut value = 0u32;
    for &byte in bytes {
        if !byte.is_ascii_digit() {
            return None;
        }
        value = value.checked_mul(10)?.checked_add((byte - b'0') as u32)?;
    }
    Some(value)
}

fn current_pid() -> u32 {
    unsafe { (*current_task()).tgid.load(Ordering::Acquire) }
}

fn task_exists(pid: u32) -> bool {
    crate::proc::find(pid) != core::ptr::null_mut()
        || sched::with_user_task(pid, |_| ()).is_some()
}

fn basename(path: &[u8]) -> &[u8] {
    match path.iter().rposition(|&byte| byte == b'/') {
        Some(pos) => &path[pos + 1..],
        None => path,
    }
}

pub fn lookup(rel: &[u8]) -> Option<Node> {
    if rel.is_empty() || rel == b"/" {
        return Some(Node::Dir);
    }
    let (first, rest) = split(rel);
    if first == b"self" {
        if rest.is_empty() {
            return Some(Node::Link(Link::SelfPid));
        }
        return lookup_pid(current_pid(), rest);
    }
    if let Some(file) = static_file(first) {
        return if rest.is_empty() {
            Some(Node::File(file))
        } else {
            None
        };
    }
    let pid = parse_u32(first)?;
    lookup_pid(pid, rest)
}

fn lookup_pid(pid: u32, rest: &[u8]) -> Option<Node> {
    if !task_exists(pid) {
        return None;
    }
    if rest.is_empty() {
        return Some(Node::Dir);
    }
    let (name, tail) = split(rest);
    let node = match name {
        b"stat" => Node::File(File::PidStat(pid)),
        b"cmdline" => Node::File(File::PidCmdline(pid)),
        b"status" => Node::File(File::PidStatus(pid)),
        b"comm" => Node::File(File::PidComm(pid)),
        b"exe" => Node::Link(Link::Exe(pid)),
        b"cwd" => Node::Link(Link::Cwd(pid)),
        b"fd" => {
            if tail.is_empty() {
                return Some(Node::Dir);
            }
            let (fd, after) = split(tail);
            if !after.is_empty() {
                return None;
            }
            Node::Link(Link::Fd(pid, parse_u32(fd)? as usize))
        }
        b"task" => {
            if tail.is_empty() {
                return Some(Node::Dir);
            }
            let (thread, after) = split(tail);
            let tid = parse_u32(thread)?;
            let same_group = sched::with_user_task(tid, |t| {
                t.tgid.load(Ordering::Acquire) == pid
            })
            .unwrap_or(false);
            if !same_group {
                return None;
            }
            if after.is_empty() {
                return Some(Node::Dir);
            }
            return lookup_pid(tid, after);
        }
        _ => return None,
    };
    if !tail.is_empty() && !matches!(name, b"fd" | b"task") {
        return None;
    }
    Some(node)
}



fn inode_for(rel: &[u8]) -> u64 {
    // FNV-1a over the path: stable enough for stat/readdir consumers.
    let mut hash = 0xcbf2_9ce4_8422_2325u64;
    for &byte in rel {
        hash ^= byte as u64;
        hash = hash.wrapping_mul(0x100_0000_01b3);
    }
    0x7000_0000_0000_0000 | (hash & 0x0fff_ffff)
}

fn make_entry(name: &[u8], mode: u32, ino: u64) -> crate::fs::DirEntry {
    let mut entry = crate::fs::DirEntry {
        name: [0; 64],
        name_len: name.len(),
        ino,
        mode,
    };
    entry.name[..name.len()].copy_from_slice(name);
    entry
}

fn static_entry(index: usize) -> Option<crate::fs::DirEntry> {
    if index < STATIC.len() {
        let (name, _) = STATIC[index];
        let mut rel = [0u8; 16];
        rel[..name.len()].copy_from_slice(name);
        return Some(make_entry(
            name,
            0o100444,
            inode_for(&rel[..name.len()]),
        ));
    }
    if index == STATIC.len() {
        return Some(make_entry(b"self", 0o120777, inode_for(b"self")));
    }
    let mut pids = [0u32; 64];
    let n = crate::proc::user_pids(&mut pids);
    if index - STATIC.len() - 1 < n {
        let pid = pids[index - STATIC.len() - 1];
        let mut name = [0u8; 10];
        let len = format_u32(pid, &mut name);
        let mut rel = [0u8; 12];
        rel[..len].copy_from_slice(&name[..len]);
        return Some(make_entry(&name[..len], 0o040555, inode_for(&rel[..len])));
    }
    None
}

fn pid_entries(pid: u32, index: usize) -> Option<crate::fs::DirEntry> {
    // `/proc/<pid>` and `/proc/<pid>/task/<pid>` share the same children.
    let names: [&[u8]; 8] = [
        b"stat", b"cmdline", b"status", b"comm", b"exe", b"cwd", b"fd", b"task",
    ];
    let modes: [u32; 8] = [
        0o100444, 0o100444, 0o100444, 0o100444, 0o120777, 0o120777, 0o040555, 0o040555,
    ];
    if index >= names.len() {
        return None;
    }
    let mut rel = [0u8; 32];
    let rel_len = format_u32(pid, &mut rel);
    rel[rel_len] = b'/';
    rel[rel_len + 1..rel_len + 1 + names[index].len()].copy_from_slice(names[index]);
    let full_len = rel_len + 1 + names[index].len();
    Some(make_entry(
        names[index],
        modes[index],
        inode_for(&rel[..full_len]),
    ))
}

pub fn dir_entry(rel: &[u8], index: usize) -> Option<crate::fs::DirEntry> {
    let rel = rel.strip_prefix(b"/").unwrap_or(rel);
    let rel = rel.strip_suffix(b"/").unwrap_or(rel);
    if rel.is_empty() {
        return static_entry(index);
    }
    let (first, rest) = split(rel);
    if first == b"self" {
        return dir_entry_pid(current_pid(), rest, index);
    }
    if let Some(pid) = parse_u32(first) {
        return dir_entry_pid(pid, rest, index);
    }
    None
}

fn dir_entry_pid(pid: u32, rest: &[u8], index: usize) -> Option<crate::fs::DirEntry> {
    if !task_exists(pid) {
        return None;
    }
    if rest.is_empty() {
        return pid_entries(pid, index);
    }
    let (name, tail) = split(rest);
    match name {
        b"task" => {
            if tail.is_empty() {
                let tid = sched::tgid_task_id(pid, index)?;
                let mut buf = [0u8; 10];
                let len = format_u32(tid, &mut buf);
                return Some(make_entry(&buf[..len], 0o040555, inode_for(b"task")));
            }
            let (thread, after) = split(tail);
            let tid = parse_u32(thread)?;
            let same_group = sched::with_user_task(tid, |t| {
                t.tgid.load(Ordering::Acquire) == pid
            })
            .unwrap_or(false);
            if !same_group {
                return None;
            }
            if after.is_empty() {
                return pid_entries(tid, index);
            }
            dir_entry_pid(tid, after, index)
        }
        b"fd" => {
            if !tail.is_empty() {
                return None;
            }
            if pid != current_pid() {
                return None;
            }
            let as_ = unsafe { (*current_task()).mm };
            if as_.is_null() {
                return None;
            }
            let fd = unsafe { (*as_).nth_fd(index)? };
            let mut buf = [0u8; 10];
            let len = format_u32(fd as u32, &mut buf);
            Some(make_entry(&buf[..len], 0o120777, inode_for(b"fd")))
        }
        _ => None,
    }
}

struct Buf {
    data: [u8; 1024],
    len: usize,
}

impl Buf {
    fn new() -> Self {
        Self {
            data: [0; 1024],
            len: 0,
        }
    }

    fn push(&mut self, bytes: &[u8]) {
        let n = core::cmp::min(bytes.len(), self.data.len().saturating_sub(self.len));
        self.data[self.len..self.len + n].copy_from_slice(&bytes[..n]);
        self.len += n;
    }

    fn num(&mut self, mut value: u64) {
        let mut tmp = [0u8; 20];
        let mut i = tmp.len();
        if value == 0 {
            self.push(b"0");
            return;
        }
        while value != 0 {
            i -= 1;
            tmp[i] = b'0' + (value % 10) as u8;
            value /= 10;
        }
        self.push(&tmp[i..]);
    }


    fn get(&self) -> &[u8] {
        &self.data[..self.len]
    }
}

fn format_u32(value: u32, out: &mut [u8]) -> usize {
    let mut tmp = [0u8; 10];
    let mut len = 0;
    let mut v = value;
    if v == 0 {
        tmp[9] = b'0';
        len = 1;
    }
    while v != 0 {
        len += 1;
        tmp[10 - len] = b'0' + (v % 10) as u8;
        v /= 10;
    }
    let n = core::cmp::min(out.len(), len);
    out[..n].copy_from_slice(&tmp[10 - len..][..n]);
    n
}

#[derive(Clone, Copy)]
struct TaskSnap {
    pid: u32,
    tgid: u32,
    ppid: u32,
    pgid: u32,
    sid: u32,
    state: u8,
    name_len: usize,
    name: [u8; 16],
    path_len: usize,
    path: [u8; 64],
    memory: crate::mm::MemoryStats,
}

fn task_snapshot(t: &Task) -> TaskSnap {
    let mut name = [0u8; 16];
    let name_bytes = t.name.as_bytes();
    let name_len = core::cmp::min(name_bytes.len(), name.len());
    name[..name_len].copy_from_slice(&name_bytes[..name_len]);
    let path = t.exec_path.lock();
    let tgid = t.tgid.load(Ordering::Acquire);
    let mut out = TaskSnap {
        pid: t.id,
        tgid,
        ppid: crate::proc::parent_pid(tgid),
        pgid: crate::proc::pgid(tgid),
        sid: crate::proc::sid(tgid),
        state: t.state.load(Ordering::Acquire),
        name_len,
        name,
        path_len: path.get().len(),
        path: [0; 64],
        memory: unsafe { (*t.mm).memory_stats() },
    };
    out.path[..out.path_len].copy_from_slice(path.get());
    out
}

fn snapshot(pid: u32) -> Option<TaskSnap> {
    let mut snap = sched::with_process_task(pid, task_snapshot)
        .or_else(|| sched::with_user_task(pid, task_snapshot))?;
    // The stat/status files are named by the requested pid or tid, not by
    // whichever thread happened to satisfy the lookup.
    snap.pid = pid;
    Some(snap)
}

fn state_char(state: u8) -> u8 {
    match state {
        sched::TASK_RUNNING | sched::TASK_RUNNABLE => b'R',
        sched::TASK_BLOCKED => b'S',
        sched::TASK_STOPPED => b'T',
        _ => b'Z',
    }
}

fn comm(snap: &TaskSnap) -> &[u8] {
    if snap.path_len != 0 {
        basename(&snap.path[..snap.path_len])
    } else {
        &snap.name[..snap.name_len]
    }
}

fn generate(file: File, out: &mut Buf) {
    match file {
        File::Version => {
            out.push(b"Linux version ");
            out.push(env!("CARGO_PKG_VERSION").as_bytes());
            out.push(b"-canq (canq@canq) #1 SMP riscv64\n");
        }
        File::CpuInfo => {
            let mut cpu = 0;
            while cpu < crate::cpu::MAX_CPUS {
                out.push(b"processor\t: ");
                out.num(cpu as u64);
                out.push(b"\nhart\t\t: ");
                out.num(cpu as u64);
                out.push(b"\nisa\t\t: rv64imafdc\nmmu\t\t: sv39\n\n");
                cpu += 1;
            }
        }
        File::MemInfo => {
            let (free, allocated, reserved) = crate::frames::stats();
            let total_kb = ((free + allocated + reserved) as u64) * 4;
            out.push(b"MemTotal:       ");
            out.num(total_kb);
            out.push(b" kB\nMemFree:        ");
            out.num((free as u64) * 4);
            out.push(b" kB\nMemAvailable:   ");
            out.num((free as u64) * 4);
            out.push(b" kB\nBuffers:        0 kB\nCached:         0 kB\nSwapTotal:      0 kB\nSwapFree:       0 kB\n");
            let slab_kb = (crate::slab_kernel::slab_bytes() / 1024) as u64;
            out.push(b"Slab:           ");
            out.num(slab_kb);
            out.push(b" kB\nSReclaimable:   0 kB\nSUnreclaim:     ");
            out.num(slab_kb);
            let vmalloc = crate::vmalloc::stats();
            out.push(b" kB\nVmallocTotal:   ");
            out.num((vmalloc.total_bytes / 1024) as u64);
            out.push(b" kB\nVmallocUsed:    ");
            out.num((vmalloc.used_bytes / 1024) as u64);
            out.push(b" kB\nVmallocFree:    ");
            out.num((vmalloc.free_bytes / 1024) as u64);
            out.push(b" kB\nVmallocPending: ");
            out.num(vmalloc.pending_ranges as u64);
            out.push(b" ranges\nPageTables:     ");
            out.num((crate::proc::total_page_table_bytes() / 1024) as u64);
            out.push(b" kB\nPcpCached:      ");
            out.num(crate::frames::cached_frames() as u64);
            out.push(b" pages\n");
        }
        File::SlabInfo => {
            out.push(b"slabinfo - version: 2.1\n");
            out.push(b"# name active_objs num_objs objsize pages\n");
            let stats = crate::slab_kernel::stats();
            let chunk_size = crate::slab_kernel::chunk_size();
            let mut i = 0;
            while i < stats.len() {
                let bin = stats[i];
                out.push(b"size-");
                out.num(bin.block_size as u64);
                out.push(b" ");
                out.num(bin.in_use as u64);
                out.push(b" ");
                out.num((bin.chunks * chunk_size / bin.block_size) as u64);
                out.push(b" ");
                out.num(bin.block_size as u64);
                out.push(b" ");
                out.num((bin.chunks * chunk_size / 4096) as u64);
                out.push(b"\n");
                i += 1;
            }
            let fallback = crate::slab_kernel::fallback_stats();
            out.push(b"fallback used_blocks=");
            out.num(fallback.used_blocks as u64);
            out.push(b" free_blocks=");
            out.num(fallback.free_blocks as u64);
            out.push(b" used_bytes=");
            out.num(fallback.used_bytes as u64);
            out.push(b" free_bytes=");
            out.num(fallback.free_bytes as u64);
            out.push(b"\n");
            let segments = crate::slab_kernel::segment_stats();
            out.push(b"segments=");
            out.num(segments.segments as u64);
            out.push(b" free_pages=");
            out.num(segments.free_pages as u64);
            out.push(b" virtual_segments=");
            out.num(segments.virtual_segments as u64);
            out.push(b" virtual_chunks=");
            out.num(segments.virtual_chunks as u64);
            out.push(b" virtual_bytes=");
            out.num(segments.virtual_bytes as u64);
            out.push(b" mapped_bytes=");
            out.num(segments.virtual_mapped_bytes as u64);
            out.push(b"\n");
        }
        File::Mounts => {
            out.push(b"/dev/root / initramfs ro,relatime 0 0\n");
            out.push(b"tmpfs /tmp tmpfs rw,relatime 0 0\n");
            out.push(b"tmpfs /run tmpfs rw,relatime 0 0\n");
            out.push(b"tmpfs /dev/shm tmpfs rw,relatime 0 0\n");
            out.push(b"pfs /persist pfs rw,relatime 0 0\n");
            out.push(b"devtmpfs /dev devtmpfs rw,relatime 0 0\n");
            out.push(b"proc /proc proc rw,relatime 0 0\n");
        }
        File::Stat => {
            let mut cpu = 0;
            while cpu < crate::cpu::MAX_CPUS {
                if cpu == 0 {
                    out.push(b"cpu  0 0 0 0 0 0 0 0 0 0\n");
                }
                out.push(b"cpu");
                out.num(cpu as u64);
                out.push(b" 0 0 0 0 0 0 0 0 0 0\n");
                cpu += 1;
            }
            out.push(b"intr 0\nctxt 0\nbtime 0\nprocesses 0\nprocs_running 1\nprocs_blocked 0\n");
        }
        File::Uptime => {
            let ticks = crate::trap::rdtime();
            let secs = ticks / 10_000_000;
            out.num(secs);
            out.push(b".00 ");
            out.num(secs);
            out.push(b".00\n");
        }
        File::PidStat(pid) => {
            if let Some(snap) = snapshot(pid) {
                out.num(snap.pid as u64);
                out.push(b" (");
                out.push(comm(&snap));
                out.push(b") ");
                out.push(&[state_char(snap.state)]);
                out.push(b" ");
                out.num(snap.ppid as u64);
                out.push(b" ");
                out.num(snap.pgid as u64);
                out.push(b" ");
                out.num(snap.sid as u64);
                // Fields after rss: rss_rlim, start_code, end_code,
                // start_stack, kstk_esp, kstk_eip, signal, blocked,
                // sigignore, sigcatch, wchan, nswap, cnswap, exit_signal,
                // and last_seen_on_cpu.  BusyBox's fast parser skips these
                // unconditionally, so the line must not end early.
                out.push(b" 0 -1 0 0 0 0 0 0 0 0 20 0 ");
                out.num(sched::tgid_thread_count(snap.tgid) as u64);
                out.push(
                    b" 0 0 0 0 0 0 0 0 0 0 0 0 0 0 0 0 0 0 0\n",
                );
            }
        }
        File::PidCmdline(pid) => {
            if let Some(snap) = snapshot(pid) {
                if snap.path_len != 0 {
                    out.push(&snap.path[..snap.path_len]);
                } else {
                    out.push(&snap.name[..snap.name_len]);
                }
                out.push(b"\0");
            }
        }
        File::PidStatus(pid) => {
            if let Some(snap) = snapshot(pid) {
                out.push(b"Name:\t");
                out.push(comm(&snap));
                out.push(b"\nState:\t");
                out.push(&[state_char(snap.state)]);
                out.push(b" (running)\nPid:\t");
                out.num(snap.pid as u64);
                out.push(b"\nPPid:\t");
                out.num(snap.ppid as u64);
                out.push(b"\nUid:\t0\t0\t0\t0\nGid:\t0\t0\t0\t0\nThreads:\t");
                out.num(sched::tgid_thread_count(snap.tgid) as u64);
                out.push(b"\nVmSize:\t");
                out.num((snap.memory.vm_bytes / 1024) as u64);
                out.push(b" kB\nVmRSS:\t");
                out.num((snap.memory.rss_bytes / 1024) as u64);
                out.push(b" kB\nVmPTE:\t");
                out.num((snap.memory.page_table_bytes / 1024) as u64);
                out.push(b" kB\n");
            }
        }
        File::PidComm(pid) => {
            if let Some(snap) = snapshot(pid) {
                out.push(comm(&snap));
                out.push(b"\n");
            }
        }
    }
}

pub fn read(file: File, offset: usize, dst: &mut [u8]) -> Result<usize, isize> {
    let mut out = Buf::new();
    generate(file, &mut out);
    let data = out.get();
    if offset >= data.len() {
        return Ok(0);
    }
    let n = core::cmp::min(dst.len(), data.len() - offset);
    dst[..n].copy_from_slice(&data[offset..offset + n]);
    Ok(n)
}

pub fn inode(file: File) -> u64 {
    let key = match file {
        File::Version => 1,
        File::CpuInfo => 2,
        File::MemInfo => 3,
        File::SlabInfo => 7,
        File::Mounts => 4,
        File::Stat => 5,
        File::Uptime => 6,
        File::PidStat(pid) => 0x100 + (pid as u64) * 8,
        File::PidCmdline(pid) => 0x101 + (pid as u64) * 8,
        File::PidStatus(pid) => 0x102 + (pid as u64) * 8,
        File::PidComm(pid) => 0x103 + (pid as u64) * 8,
    };
    0x7000_0000_0000_0000 | key
}

pub fn len(file: File) -> usize {
    let mut out = Buf::new();
    generate(file, &mut out);
    out.len
}

pub fn readlink(link: Link, out: &mut [u8]) -> Result<usize, isize> {
    let mut buf = [0u8; 64];
    let len = match link {
        Link::SelfPid => format_u32(current_pid(), &mut buf),
        Link::Exe(pid) => {
            let snap = snapshot(pid).ok_or(ENOENT)?;
            let target = if snap.path_len != 0 {
                &snap.path[..snap.path_len]
            } else {
                &snap.name[..snap.name_len]
            };
            buf[..target.len()].copy_from_slice(target);
            target.len()
        }
        Link::Cwd(pid) => {
            if pid != current_pid() {
                return Err(ENOENT);
            }
            let as_ = unsafe { (*current_task()).mm };
            if as_.is_null() {
                return Err(ENOENT);
            }
            let cwd = unsafe { (*as_).cwd() };
            buf[..cwd.len()].copy_from_slice(cwd);
            cwd.len()
        }
        Link::Fd(pid, fd) => {
            if pid != current_pid() {
                return Err(ENOENT);
            }
            let as_ = unsafe { (*current_task()).mm };
            if as_.is_null() {
                return Err(ENOENT);
            }
            unsafe { (*as_).fd_link(fd, &mut buf) }.ok_or(ENOENT)?
        }
    };
    if out.is_empty() {
        return Err(ENAMETOOLONG);
    }
    let n = core::cmp::min(out.len(), len);
    out[..n].copy_from_slice(&buf[..n]);
    Ok(n)
}
