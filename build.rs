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
}
