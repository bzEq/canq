//! Minimal ELF64 executable loader for x86_64 user processes.

use core::convert::TryInto;
use core::ptr;

use crate::addr::{HHDM_BASE, USER_INTERP_BASE, USER_PIE_BASE, USER_STACK_TOP, USER_TOP};
use crate::mm::{AddressSpace, PROT_EXEC, PROT_READ, PROT_WRITE};
use crate::page_table::{
    align_down, align_up, copy_kernel_half, walk, FrameSource, PageTableBuilder, PAGE_SIZE,
    PTE_ADDR_MASK, PTE_NX, PTE_PRESENT, PTE_USER, PTE_WRITE,
};

const PT_LOAD: u32 = 1;
const PF_X: u32 = 1;
const PF_W: u32 = 2;
const ELFCLASS64: u8 = 2;
const ELFDATA2LSB: u8 = 1;
const ET_EXEC: u16 = 2;
const ET_DYN: u16 = 3;
const PT_INTERP: u32 = 3;
const EM_X86_64: u16 = 62;

pub struct LoadedImage {
    pub entry: u64,
    pub stack: u64,
    pub aspace: AddressSpace,
}

fn rd16(elf: &[u8], offset: usize) -> Result<u16, &'static str> {
    let bytes = elf.get(offset..offset + 2).ok_or("truncated ELF")?;
    Ok(u16::from_le_bytes(bytes.try_into().unwrap()))
}

fn rd32(elf: &[u8], offset: usize) -> Result<u32, &'static str> {
    let bytes = elf.get(offset..offset + 4).ok_or("truncated ELF")?;
    Ok(u32::from_le_bytes(bytes.try_into().unwrap()))
}

fn rd64(elf: &[u8], offset: usize) -> Result<u64, &'static str> {
    let bytes = elf.get(offset..offset + 8).ok_or("truncated ELF")?;
    Ok(u64::from_le_bytes(bytes.try_into().unwrap()))
}

unsafe fn write_va(root: u64, va: u64, bytes: &[u8]) -> Result<(), &'static str> {
    let mut done = 0usize;
    while done < bytes.len() {
        let cur = va + done as u64;
        let page = cur & !(PAGE_SIZE - 1);
        let mapping = walk(root, page, HHDM_BASE).ok_or("stack page missing")?;
        if mapping.level != 1 || mapping.flags & PTE_USER == 0 {
            return Err("stack page not user-mapped");
        }
        let page_offset = (cur & (PAGE_SIZE - 1)) as usize;
        let n = core::cmp::min(PAGE_SIZE as usize - page_offset, bytes.len() - done);
        ptr::copy_nonoverlapping(
            bytes.as_ptr().add(done),
            (HHDM_BASE + (mapping.phys & PTE_ADDR_MASK) + page_offset as u64) as *mut u8,
            n,
        );
        done += n;
    }
    Ok(())
}

unsafe fn push_u64(root: u64, sp: &mut u64, value: u64) -> Result<(), &'static str> {
    *sp -= 8;
    write_va(root, *sp, &value.to_le_bytes())
}

const AT_NULL: u64 = 0;
const AT_PHDR: u64 = 3;
const AT_PHENT: u64 = 4;
const AT_PHNUM: u64 = 5;
const AT_PAGESZ: u64 = 6;
const AT_BASE: u64 = 7;
const AT_FLAGS: u64 = 8;
const AT_ENTRY: u64 = 9;
const AT_UID: u64 = 11;
const AT_EUID: u64 = 12;
const AT_GID: u64 = 13;
const AT_EGID: u64 = 14;
const AT_PLATFORM: u64 = 15;
const AT_HWCAP: u64 = 16;
const AT_CLKTCK: u64 = 17;
const AT_SECURE: u64 = 23;
const AT_RANDOM: u64 = 25;
const AT_EXECFN: u64 = 31;

pub const MAX_STRING_ARGS: usize = 64;
pub const MAX_STRING_LEN: usize = 512;

/// Fixed-size argument/environment table read from the old user stack.
#[derive(Clone, Copy)]
pub struct StringTable {
    data: [[u8; MAX_STRING_LEN]; MAX_STRING_ARGS],
    len: [u8; MAX_STRING_ARGS],
    count: usize,
}

impl StringTable {
    pub const EMPTY: Self = Self {
        data: [[0; MAX_STRING_LEN]; MAX_STRING_ARGS],
        len: [0; MAX_STRING_ARGS],
        count: 0,
    };

    fn get(&self, index: usize) -> &[u8] {
        &self.data[index][..self.len[index] as usize]
    }

    pub fn reset(&mut self) {
        self.count = 0;
    }

    /// Read a NULL-terminated vector of string pointers into this table.
    ///
    /// # Safety
    /// The pointers are validated through the current address space; invalid
    /// memory yields an error instead of being dereferenced.
    pub unsafe fn read_into(&mut self, ptrs: u64) -> Result<(), &'static str> {
        self.count = 0;
        if ptrs == 0 {
            return Ok(());
        }
        loop {
            if self.count == MAX_STRING_ARGS {
                return Err("too many arguments");
            }
            let mut raw = [0u8; 8];
            if !crate::mm::read_user_bytes(ptrs + (self.count * 8) as u64, &mut raw) {
                return Err("bad argument vector");
            }
            let ptr = u64::from_ne_bytes(raw);
            if ptr == 0 {
                return Ok(());
            }

            let mut len = 0usize;
            while len < MAX_STRING_LEN {
                let mut byte = [0u8; 1];
                if !crate::mm::read_user_bytes(ptr + len as u64, &mut byte) {
                    return Err("bad argument string");
                }
                if byte[0] == 0 {
                    self.len[self.count] = len as u8;
                    self.count += 1;
                    break;
                }
                self.data[self.count][len] = byte[0];
                len += 1;
            }
            if len == MAX_STRING_LEN {
                return Err("argument too long");
            }
        }
    }

    /// Read a NULL-terminated vector of string pointers from user memory.
    ///
    /// # Safety
    /// The pointers are validated through the current address space; invalid
    /// memory yields an error instead of being dereferenced.
    pub unsafe fn read(ptrs: u64) -> Result<Self, &'static str> {
        let mut table = Self::EMPTY;
        table.read_into(ptrs)?;
        Ok(table)
    }
}

unsafe fn push_string(root: u64, sp: &mut u64, bytes: &[u8]) -> Result<u64, &'static str> {
    *sp -= (bytes.len() + 1) as u64;
    write_va(root, *sp, bytes)?;
    write_va(root, *sp + bytes.len() as u64, &[0])?;
    Ok(*sp)
}

unsafe fn build_stack(
    root: u64,
    at_entry: u64,
    at_base: u64,
    phdr: u64,
    phnum: u64,
    phentsize: u64,
    path: &[u8],
    argv: &StringTable,
    envp: &StringTable,
) -> Result<u64, &'static str> {
    let mut sp = USER_STACK_TOP;

    let mut arg_vas = [0u64; MAX_STRING_ARGS];
    let arg_count = if argv.count == 0 { 1 } else { argv.count };
    if argv.count == 0 {
        arg_vas[0] = push_string(root, &mut sp, path)?;
    } else {
        for index in 0..argv.count {
            arg_vas[index] = push_string(root, &mut sp, argv.get(index))?;
        }
    }

    let mut env_vas = [0u64; MAX_STRING_ARGS];
    for index in 0..envp.count {
        env_vas[index] = push_string(root, &mut sp, envp.get(index))?;
    }

    let platform = push_string(root, &mut sp, b"x86_64")?;
    sp -= 16;
    let random = sp;
    write_va(root, random, &[0u8; 16])?;
    let execfn = push_string(root, &mut sp, path)?;

    let auxv = [
        (AT_HWCAP, 0),
        (AT_ENTRY, at_entry),
        (AT_PHDR, phdr),
        (AT_PHENT, phentsize),
        (AT_PHNUM, phnum),
        (AT_PAGESZ, PAGE_SIZE),
        (AT_BASE, at_base),
        (AT_FLAGS, 0),
        (AT_UID, 0),
        (AT_EUID, 0),
        (AT_GID, 0),
        (AT_EGID, 0),
        (AT_SECURE, 0),
        (AT_CLKTCK, 100),
        (AT_RANDOM, random),
        (AT_PLATFORM, platform),
        (AT_EXECFN, execfn),
        (AT_NULL, 0),
    ];

    // Keep the final stack pointer 16-byte aligned.  All entries are 8 bytes.
    let qwords = auxv.len() * 2 + 1 + envp.count + 1 + arg_count + 1;
    let unpadded = sp - (qwords * 8) as u64;
    sp -= unpadded % 16;

    for &(kind, value) in auxv.iter().rev() {
        push_u64(root, &mut sp, value)?;
        push_u64(root, &mut sp, kind)?;
    }
    push_u64(root, &mut sp, 0)?; // envp terminator
    for index in (0..envp.count).rev() {
        push_u64(root, &mut sp, env_vas[index])?;
    }
    push_u64(root, &mut sp, 0)?; // argv terminator
    for index in (0..arg_count).rev() {
        push_u64(root, &mut sp, arg_vas[index])?;
    }
    push_u64(root, &mut sp, arg_count as u64)?; // argc
    Ok(sp)
}

struct ObjectInfo {
    entry: u64,
    phdr: u64,
    phentsize: u64,
    phnum: u64,
}

/// Map every PT_LOAD segment of one ELF object and return its entry point and
/// program-header address.
unsafe fn map_object(
    root: u64,
    aspace: &mut AddressSpace,
    pt: &mut PageTableBuilder,
    elf: &[u8],
    base: u64,
) -> Result<ObjectInfo, &'static str> {
    if elf.len() < 64 || &elf[0..4] != b"\x7fELF" {
        return Err("not an ELF file");
    }
    if elf[4] != ELFCLASS64 || elf[5] != ELFDATA2LSB || elf[6] != 1 {
        return Err("unsupported ELF class/encoding");
    }
    let e_type = rd16(elf, 16)?;
    if e_type != ET_EXEC && e_type != ET_DYN {
        return Err("unsupported ELF type");
    }
    if rd16(elf, 18)? != EM_X86_64 || rd32(elf, 20)? != 1 {
        return Err("unsupported ELF machine or version");
    }
    let base = if e_type == ET_EXEC { 0 } else { base };
    if e_type == ET_DYN && base == 0 {
        return Err("ET_DYN without a load base");
    }

    let e_entry = rd64(elf, 24)?;
    let phoff = rd64(elf, 32)? as usize;
    let phentsize = rd16(elf, 54)? as usize;
    let phnum = rd16(elf, 56)? as usize;
    if phentsize != 56 || phnum == 0 {
        return Err("bad program header table");
    }
    let ph_end = phoff
        .checked_add(
            phentsize
                .checked_mul(phnum)
                .ok_or("program headers overflow")?,
        )
        .ok_or("program headers overflow")?;
    if ph_end > elf.len() {
        return Err("program headers outside the file");
    }
    let entry = base
        .checked_add(e_entry)
        .filter(|entry| *entry < USER_TOP)
        .ok_or("entry point outside the user half")?;

    let mut phdr_va = 0u64;
    for index in 0..phnum {
        let offset = phoff + index * phentsize;
        let p_type = rd32(elf, offset)?;
        if p_type != PT_LOAD {
            continue;
        }
        let p_flags = rd32(elf, offset + 4)?;
        let p_offset = rd64(elf, offset + 8)? as usize;
        let p_vaddr = rd64(elf, offset + 16)?;
        let p_filesz = rd64(elf, offset + 32)? as usize;
        let p_memsz = rd64(elf, offset + 40)? as usize;

        if p_memsz < p_filesz {
            return Err("segment memory size below file size");
        }
        if p_offset
            .checked_add(p_filesz)
            .map_or(true, |end| end > elf.len())
        {
            return Err("segment data outside the file");
        }
        if p_filesz == 0 && p_memsz == 0 {
            continue;
        }

        let vaddr = base
            .checked_add(p_vaddr)
            .ok_or("segment address overflow")?;
        let start = align_down(vaddr, PAGE_SIZE);
        let end = align_up(vaddr.wrapping_add(p_memsz as u64), PAGE_SIZE);
        if end <= start || end > USER_TOP + 1 {
            return Err("segment outside the user half");
        }

        let mut prot = PROT_READ;
        let mut flags = PTE_PRESENT | PTE_USER;
        if p_flags & PF_W != 0 {
            prot |= PROT_WRITE;
            flags |= PTE_WRITE;
        }
        if p_flags & PF_X != 0 {
            prot |= PROT_EXEC;
        } else {
            flags |= PTE_NX;
        }
        if p_flags & PF_W != 0 && p_flags & PF_X != 0 {
            return Err("writable executable segment");
        }
        aspace.add_vma(start, end, prot);

        if p_offset <= phoff && phoff < p_offset + p_filesz {
            phdr_va = vaddr + (phoff - p_offset) as u64;
        }

        let mut page = start;
        while page < end {
            let mapping = walk(root, page, HHDM_BASE);
            let pa = match mapping {
                Some(mapping) if mapping.level == 1 => mapping.phys & PTE_ADDR_MASK,
                Some(_) => return Err("huge page in an ELF segment"),
                None => pt.alloc_zeroed_frame(),
            };
            pt.map_4k(page, pa, flags);

            let copy_start = core::cmp::max(page, vaddr);
            let copy_end = core::cmp::min(page + PAGE_SIZE, vaddr.wrapping_add(p_filesz as u64));
            if copy_start < copy_end {
                let dst_off = copy_start - page;
                let src_off = p_offset + (copy_start - vaddr) as usize;
                let n = (copy_end - copy_start) as usize;
                ptr::copy_nonoverlapping(
                    elf.as_ptr().add(src_off),
                    (HHDM_BASE + pa + dst_off) as *mut u8,
                    n,
                );
            }
            page += PAGE_SIZE;
        }
    }

    Ok(ObjectInfo {
        entry,
        phdr: phdr_va,
        phentsize: phentsize as u64,
        phnum: phnum as u64,
    })
}

fn interp_path<'a>(elf: &'a [u8]) -> Result<Option<&'a [u8]>, &'static str> {
    let phoff = rd64(elf, 32)? as usize;
    let phentsize = rd16(elf, 54)? as usize;
    let phnum = rd16(elf, 56)? as usize;
    for index in 0..phnum {
        let offset = phoff + index * phentsize;
        if rd32(elf, offset)? != PT_INTERP {
            continue;
        }
        let p_offset = rd64(elf, offset + 8)? as usize;
        let p_filesz = rd64(elf, offset + 32)? as usize;
        let data = elf
            .get(p_offset..p_offset.checked_add(p_filesz).ok_or("interp overflow")?)
            .ok_or("interpreter path outside the file")?;
        let len = data
            .iter()
            .position(|&byte| byte == 0)
            .unwrap_or(data.len());
        if len == 0 {
            return Err("empty interpreter path");
        }
        return Ok(Some(&data[..len]));
    }
    Ok(None)
}

/// Load an ELF64 executable and, when present, its PT_INTERP into a new user
/// address space.
///
/// # Safety
/// `kernel_root` must be the active kernel PML4; `source` must return frames
/// covered by the HHDM.
pub unsafe fn load(
    source: &mut dyn FrameSource,
    kernel_root: u64,
    elf: &[u8],
    path: &[u8],
    argv: &StringTable,
    envp: &StringTable,
) -> Result<LoadedImage, &'static str> {
    let e_type = rd16(elf, 16)?;
    let main_base = if e_type == ET_DYN { USER_PIE_BASE } else { 0 };

    let root = source.alloc_frame();
    crate::page_table::zero_frame(HHDM_BASE, root);
    copy_kernel_half(root, kernel_root, HHDM_BASE);

    let mut aspace = AddressSpace::EMPTY;
    aspace.root = root;
    let mut pt = PageTableBuilder::from_root(HHDM_BASE, source, root, false);

    let main = map_object(root, &mut aspace, &mut pt, elf, main_base)?;
    let (entry, at_base) = match interp_path(elf)? {
        Some(interp) => {
            let index = crate::vfs::lookup(interp).ok_or("interpreter not found")?;
            let data = crate::vfs::data(index).ok_or("interpreter not a file")?;
            let interp_type = rd16(data, 16)?;
            let interp_base = if interp_type == ET_DYN {
                USER_INTERP_BASE
            } else {
                0
            };
            let info = map_object(root, &mut aspace, &mut pt, data, interp_base)?;
            (info.entry, interp_base)
        }
        None => (main.entry, 0),
    };

    const STACK_PAGES: u64 = 256;
    let stack_lo = USER_STACK_TOP - STACK_PAGES * PAGE_SIZE;
    aspace.add_vma(stack_lo, USER_STACK_TOP, PROT_READ | PROT_WRITE);
    aspace.map_brk_window();
    let mut page = stack_lo;
    while page < USER_STACK_TOP {
        let frame = pt.alloc_zeroed_frame();
        pt.map_4k(page, frame, PTE_PRESENT | PTE_USER | PTE_WRITE | PTE_NX);
        page += PAGE_SIZE;
    }
    drop(pt);

    let stack = build_stack(
        root,
        main.entry,
        at_base,
        main.phdr,
        main.phnum,
        main.phentsize,
        path,
        argv,
        envp,
    )?;
    Ok(LoadedImage {
        entry,
        stack,
        aspace,
    })
}
