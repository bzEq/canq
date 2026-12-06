fn main() {
    // Declare the board cfg so rustc's check-cfg lint stays quiet when
    // build-rp2350.sh passes --cfg rp2350 via RUSTFLAGS.
    println!("cargo::rustc-check-cfg=cfg(rp2350)");
    let dir = std::env::var("CARGO_MANIFEST_DIR").unwrap();
    // CANQ_BOARD=rp2350 (set by build-rp2350.sh) selects the RP2350 link
    // layout: XIP flash + SRAM with the picobin image definition block
    // first. Everything else keeps the QEMU virt layout.
    let linker = if std::env::var("CANQ_BOARD").as_deref() == Ok("rp2350") {
        "linker_rp2350.ld"
    } else {
        "linker.ld"
    };
    println!("cargo:rustc-link-arg=-T{dir}/{linker}");
    println!("cargo:rustc-link-arg=--no-relax");
    println!("cargo:rerun-if-changed=linker.ld");
    println!("cargo:rerun-if-changed=linker_rp2350.ld");
    println!("cargo:rerun-if-env-changed=CANQ_BOARD");

    // Wi-Fi credentials live in a git-ignored wifi.conf at the repo root.
    // Generate a copy for include_str!; a missing file yields an empty
    // config, so a fresh checkout still builds and simply skips the join.
    let conf = std::fs::read_to_string(format!("{dir}/wifi.conf")).unwrap_or_default();
    let out = std::env::var("OUT_DIR").unwrap();
    std::fs::write(format!("{out}/wifi.conf"), conf).unwrap();
    println!("cargo:rerun-if-changed=wifi.conf");
}
