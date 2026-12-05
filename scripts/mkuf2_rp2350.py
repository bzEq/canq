#!/usr/bin/env python3
"""Wrap a canq RP2350 ELF into a UF2 for drag-and-drop flashing.

Mirrors the layout of the official MicroPython RP2350 UF2 files:
  block 0    RP2XXX_ABSOLUTE filler (family 0xe48bff57): the 0xef erase
             pattern at 0x10ffff00, exactly like the stock files;
  block 1..  the RP2350_RISCV image (family 0xe48bff5a) from 0x10000000.

The image is assembled into one contiguous flash span (gaps between ELF
segments padded with 0xff) and every block carries a full 256-byte
payload, exactly like the stock files.

UF2 block layout (512 bytes, little endian), per microsoft/uf2 uf2.h:
  0x000 magic0    0x0a324655 ("UF2\\n")
  0x004 magic1    0x9e5d5157
  0x008 flags     0x2000 = family id present (0xa000 for the filler)
  0x00c target address in flash
  0x010 payload size (<= 256)
  0x014 block number within the family section
  0x018 number of blocks in the family section
  0x01c family id
  0x020 payload (padded with 0xff)
  0x1fc magicEnd  0x0ab16f30
"""
import struct
import sys

MAGIC0 = 0x0A324655
MAGIC1 = 0x9E5D5157
MAGIC_END = 0x0AB16F30
FAMILY_RISCV = 0xE48BFF5A     # RP2350_RISCV
FAMILY_ABSOLUTE = 0xE48BFF57  # RP2XXX_ABSOLUTE (filler block)
FLAG_FAMILY = 0x2000
PAYLOAD = 256


def load_segments(path):
    """Return [(paddr, bytes)] for every PT_LOAD segment with content."""
    with open(path, "rb") as f:
        data = f.read()
    if data[:4] != b"\x7fELF" or data[4] != 1:
        sys.exit("error: need a 32-bit ELF")
    machine = struct.unpack_from("<H", data, 0x12)[0]
    if machine != 243:
        sys.exit(f"error: ELF machine {machine} is not RISC-V (243)")
    e_phoff = struct.unpack_from("<I", data, 0x1C)[0]
    e_phentsize = struct.unpack_from("<H", data, 0x2A)[0]
    e_phnum = struct.unpack_from("<H", data, 0x2C)[0]
    segs = []
    for i in range(e_phnum):
        off = e_phoff + i * e_phentsize
        p_type, p_offset, _p_vaddr, p_paddr, p_filesz, _p_memsz = struct.unpack_from(
            "<6I", data, off
        )
        if p_type == 1 and p_filesz > 0:  # PT_LOAD
            segs.append((p_paddr, data[p_offset : p_offset + p_filesz]))
    segs.sort()
    return segs


def make_block(addr, payload, block_no, num_blocks, family, flags):
    n = len(payload)
    if n > PAYLOAD:
        sys.exit("error: payload chunk too large")
    blk = bytearray(512)
    struct.pack_into(
        "<8I", blk, 0, MAGIC0, MAGIC1, flags, addr, n, block_no, num_blocks, family
    )
    blk[0x20 : 0x20 + n] = payload
    struct.pack_into("<I", blk, 0x1FC, MAGIC_END)
    return bytes(blk)


def main():
    if len(sys.argv) != 3:
        sys.exit(f"usage: {sys.argv[0]} INPUT.elf OUTPUT.uf2")
    elf, out = sys.argv[1], sys.argv[2]
    segs = load_segments(elf)
    if not segs:
        sys.exit("error: no loadable segments")

    # Assemble one contiguous flash image: gaps between segments (and the
    # tail) get the 0xff erase pattern, so every block below is a full
    # 256 bytes at a monotonically increasing address.
    lo = min(paddr for paddr, _ in segs)
    hi = max(paddr + len(data) for paddr, data in segs)
    image = bytearray(b"\xff" * (hi - lo))
    for paddr, data in segs:
        image[paddr - lo : paddr - lo + len(data)] = data
    if len(image) % PAYLOAD:
        image += b"\xff" * (PAYLOAD - len(image) % PAYLOAD)
    chunks = [
        (lo + off, bytes(image[off : off + PAYLOAD]))
        for off in range(0, len(image), PAYLOAD)
    ]

    num_blocks = len(chunks)
    blocks = []
    # Stock-file filler block: 0xef pattern at 0x10ffff00, family
    # RP2XXX_ABSOLUTE, numBlocks = 2 (byte-for-byte like MicroPython's).
    blocks.append(
        make_block(0x10FFFF00, b"\xef" * PAYLOAD, 0, 2, FAMILY_ABSOLUTE, 0xA000)
    )
    for i, (addr, payload) in enumerate(chunks):
        blocks.append(
            make_block(addr, payload, i, num_blocks, FAMILY_RISCV, FLAG_FAMILY)
        )

    with open(out, "wb") as f:
        f.write(b"".join(blocks))

    lo = chunks[0][0]
    hi = chunks[-1][0] + len(chunks[-1][1])
    print(f"{elf}: {num_blocks} image blocks, flash 0x{lo:08x}..0x{hi:08x} ({hi - lo} bytes)")
    print(f"{out}: {len(blocks)} blocks total, {len(blocks) * 512} bytes")


if __name__ == "__main__":
    main()
