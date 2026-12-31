use std::path::PathBuf;

fn main() {
    println!("cargo:rustc-check-cfg=cfg(ch592_hogp)");
    // Only CH592 enables these options in shared central.rs.
    println!("cargo:rustc-check-cfg=cfg(feature, values(\"cp\", \"termination-audit\"))");
    let script = PathBuf::from(std::env::var("OUT_DIR").unwrap()).join("central.x");
    // CH573 DMA decodes only the last 16 KiB of the 18 KiB SRAM.
    std::fs::write(
        &script,
        r#"
SECTIONS {
    .dma_buffer ORIGIN(RAM) + LENGTH(RAM) - 0x330 (NOLOAD) :
        { KEEP(*(.dma_buffer)) } >RAM
}
_stack_start = ADDR(.dma_buffer);
ASSERT(SIZEOF(.dma_buffer) > 0 && SIZEOF(.dma_buffer) <= 0x330, "CH573 Central DMA size")
ASSERT(_stack_start >= 0x20004000, "CH573 Central DMA outside hardware window")
ASSERT(_stack_end + 0x1100 <= _stack_start, "CH573 Central needs at least 4352 bytes of stack")
"#,
    )
    .unwrap();
    println!("cargo:rustc-link-arg-bins=-Tlink.x");
    println!("cargo:rustc-link-arg-bins=-T{}", script.display());
    println!("cargo:rerun-if-changed=build.rs");
}
