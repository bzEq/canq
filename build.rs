use std::env;
use std::path::PathBuf;
use std::process::Command;

fn main() {
    let dir = PathBuf::from(env::var("CARGO_MANIFEST_DIR").unwrap());
    println!("cargo:rustc-link-arg=-T{}/linker.ld", dir.display());
    println!("cargo:rustc-link-arg=--no-relax");
    println!("cargo:rerun-if-changed=linker.ld");

    // Build the embedded user program as a separate freestanding ELF.  It
    // lives at 4 GiB and must use medium/static code generation.
    let cargo = env::var("CARGO").unwrap_or_else(|_| "cargo".to_string());
    let user_dir = dir.join("user");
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
    println!("cargo:rerun-if-changed={}", user_dir.join("src/main.rs").display());
    println!("cargo:rerun-if-changed={}", user_dir.join("Cargo.toml").display());
    println!("cargo:rerun-if-changed={}", user_dir.join("user.ld").display());
}
