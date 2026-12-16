use std::env;
use std::path::PathBuf;
use std::process::Command;

fn main() {
    println!("cargo:rustc-check-cfg=cfg(loom)");
    println!("cargo:rustc-check-cfg=cfg(kani)");
    println!("cargo:rustc-check-cfg=cfg(board_vf2)");
    let dir = PathBuf::from(env::var("CARGO_MANIFEST_DIR").unwrap());
    let workspace = dir
        .parent()
        .and_then(|path| path.parent())
        .expect("arch/riscv64 must sit under the workspace root")
        .to_path_buf();
    let board = env::var("CANQ_BOARD").unwrap_or_default();
    let linker = if board == "vf2" {
        println!("cargo:rustc-cfg=board_vf2");
        dir.join("linker-vf2.ld")
    } else {
        dir.join("linker.ld")
    };
    println!("cargo:rustc-link-arg=-T{}", linker.display());
    println!("cargo:rustc-link-arg=--no-relax");
    println!("cargo:rerun-if-changed={}", linker.display());
    println!("cargo:rerun-if-env-changed=CANQ_BOARD");

    // Build the embedded user program as a separate freestanding ELF.  It
    // lives at 4 GiB and must use medium/static code generation.
    let cargo = env::var("CARGO").unwrap_or_else(|_| "cargo".to_string());
    let user_dir = workspace.join("user");
    let target = "riscv64gc-unknown-none-elf";
    let target_dir = user_dir.join("target");
    let linker = user_dir.join("user.ld");
    let rustflags = format!(
        "-C link-arg=-T{} -C link-arg=--no-relax -C code-model=medium -C relocation-model=static",
        linker.display()
    );

    let status = Command::new(cargo)
        .arg("build")
        .arg("--release")
        .arg("--manifest-path")
        .arg(user_dir.join("Cargo.toml"))
        .arg("--target")
        .arg(target)
        .arg("--target-dir")
        .arg(&target_dir)
        .env("RUSTFLAGS", rustflags)
        .env_remove("CARGO_ENCODED_RUSTFLAGS")
        .status()
        .expect("failed to run cargo for the user program");
    if !status.success() {
        panic!("user program build failed");
    }

    let elf = target_dir.join(target).join("release").join("canq-user");
    assert!(elf.exists(), "user ELF not found at {}", elf.display());
    println!("cargo:rustc-env=USER_ELF={}", elf.display());

    // Build a tiny newc cpio initramfs.  Keeping the archive external to the
    // kernel makes it easy to replace this build-time image with a QEMU
    // -initrd blob later.
    let out_dir = PathBuf::from(env::var("OUT_DIR").unwrap());
    let cpio_path = out_dir.join("initramfs.cpio");
    let elf_data = std::fs::read(&elf).unwrap();
    let musl_hello = workspace.join("user/musl/hello");
    assert!(musl_hello.exists(), "musl hello fixture missing");
    let hello_data = std::fs::read(&musl_hello).unwrap();
    let hello_dyn = workspace.join("user/musl/hello-dyn");
    let ld_musl = workspace.join("user/musl/ld-musl-riscv64.so.1");
    let hello_shared = workspace.join("user/musl/hello-shared");
    let libfoo = workspace.join("user/musl/libfoo.so");
    let hello_dyn_data = std::fs::read(&hello_dyn).unwrap();
    let ld_musl_data = std::fs::read(&ld_musl).unwrap();
    let hello_shared_data = std::fs::read(&hello_shared).unwrap();
    let libfoo_data = std::fs::read(&libfoo).unwrap();
    let mut cpio = Vec::new();
    add_cpio(&mut cpio, 1, b"bin/canq-user", 0o100644, &elf_data);
    add_cpio(&mut cpio, 9, b"sbin/init", 0o100755, &elf_data);
    add_cpio(
        &mut cpio,
        10,
        b"etc/init.conf",
        0o100644,
        b"# canq init configuration\n# action command...\nsysinit /bin/sh /etc/rcS\nshell\n",
    );
    add_cpio(
        &mut cpio,
        11,
        b"etc/rcS",
        0o100644,
        b"echo \"canq init: rcS\"\n",
    );
    add_cpio(&mut cpio, 3, b"bin/hello", 0o100644, &hello_data);
    add_cpio(&mut cpio, 4, b"bin/hello-dyn", 0o100644, &hello_dyn_data);
    // The interpreter and the NEEDED `libc.so` are the same file in a real
    // root; sharing the cpio inode lets the loader skip the second mapping.
    add_cpio(
        &mut cpio,
        5,
        b"lib/ld-musl-riscv64.so.1",
        0o100644,
        &ld_musl_data,
    );
    add_cpio(&mut cpio, 5, b"lib/libc.so", 0o100644, &ld_musl_data);
    add_cpio(
        &mut cpio,
        7,
        b"bin/hello-shared",
        0o100644,
        &hello_shared_data,
    );
    add_cpio(&mut cpio, 8, b"lib/libfoo.so", 0o100644, &libfoo_data);
    add_cpio(
        &mut cpio,
        2,
        b"hello.txt",
        0o100644,
        b"hello from initramfs\n",
    );
    add_cpio(
        &mut cpio,
        9,
        b"long-directory-name-0123456789abc/long-file-name-0123456789abcdef",
        0o100644,
        b"long-path",
    );
    add_cpio(&mut cpio, 0, b"TRAILER!!!", 0, &[]);
    std::fs::write(&cpio_path, cpio).unwrap();
    println!("cargo:rustc-env=INITRAMFS={}", cpio_path.display());

    println!("cargo:rerun-if-changed={}", user_dir.join("src/main.rs").display());
    println!("cargo:rerun-if-changed={}", user_dir.join("Cargo.toml").display());
    println!("cargo:rerun-if-changed={}", user_dir.join("user.ld").display());
    println!("cargo:rerun-if-changed={}", musl_hello.display());
    println!("cargo:rerun-if-changed={}", hello_dyn.display());
    println!("cargo:rerun-if-changed={}", ld_musl.display());
    println!("cargo:rerun-if-changed={}", hello_shared.display());
    println!("cargo:rerun-if-changed={}", libfoo.display());
}

fn add_cpio(out: &mut Vec<u8>, ino: u32, name: &[u8], mode: u32, data: &[u8]) {
    let header = format!(
        "070701{:08x}{:08x}{:08x}{:08x}{:08x}{:08x}{:08x}{:08x}{:08x}{:08x}{:08x}{:08x}{:08x}",
        ino,
        mode,
        0,             // uid
        0,             // gid
        1,             // nlink
        0,             // mtime
        data.len(),
        0,             // devmajor
        0,             // devminor
        0,             // rdevmajor
        0,             // rdevminor
        name.len() + 1,
        0,             // check
    );
    assert_eq!(header.len(), 110, "newc header size");
    out.extend_from_slice(header.as_bytes());
    out.extend_from_slice(name);
    out.push(0);
    while out.len() % 4 != 0 {
        out.push(0);
    }
    out.extend_from_slice(data);
    while out.len() % 4 != 0 {
        out.push(0);
    }
}
