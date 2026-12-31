fn main() {
    println!(
        "cargo:rustc-link-search={}",
        std::env::var("CARGO_MANIFEST_DIR").unwrap()
    );
    if cfg!(feature = "volatile-peer") {
        println!("cargo:rustc-link-arg-bins=--defsym=__volatile_peer=1");
    }
    println!("cargo:rustc-link-arg-bins=-Tram-mem.x");
    println!("cargo:rustc-link-arg-bins=-Tlink.x");
    println!("cargo:rerun-if-changed=ram-mem.x");
}
