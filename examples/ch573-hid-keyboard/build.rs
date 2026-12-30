fn main() {
    let out = std::path::PathBuf::from(std::env::var("OUT_DIR").unwrap());
    let script = out.join("keyboard.x");
    std::fs::write(
        &script,
        r#"
ASSERT(_stack_end + 0x1000 <= _stack_start, "CH573 keyboard needs at least 4096 bytes of stack")
"#,
    )
    .unwrap();
    println!("cargo:rustc-link-arg-bins=-Tlink.x");
    println!("cargo:rustc-link-arg-bins=-T{}", script.display());
    println!("cargo:rerun-if-changed=build.rs");
}
