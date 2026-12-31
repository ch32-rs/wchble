fn main() {
    println!("cargo:rustc-check-cfg=cfg(ch592_hogp)");
    println!("cargo:rustc-cfg=ch592_hogp");
    println!("cargo:rustc-check-cfg=cfg(feature, values(\"cp\", \"termination-audit\"))");
    println!(
        "cargo:rustc-link-search={}",
        std::env::var("CARGO_MANIFEST_DIR").unwrap()
    );
    println!("cargo:rustc-link-arg-bins=-Tram-mem.x");
    println!("cargo:rustc-link-arg-bins=-Tlink.x");
    println!("cargo:rerun-if-changed=ram-mem.x");
}
