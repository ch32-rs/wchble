/* Compiler-generated PDU copies are on the same deadline as the radio code.
 * Extend qingke-rt's contiguous startup copy, rather than override memcpy. */
SECTIONS
{
    .highcode_mem : ALIGN(4)
    {
        *(.text.memcpy .text.memset)
        *(.text.*compiler_builtins*3mem*)
        . = ALIGN(4);
        _highcode_vma_end = .;
    } >RAM AT>FLASH
}
INSERT AFTER .highcode;

/* opt-level=s. Require 6 KiB between BSS and stack on the 26 KiB part.
 * build.rs passes this script before link.x, so LLD resolves both symbols. */
ASSERT(_stack_start - _ebss >= 6144, "CH592 central SRAM gap below 6 KiB");
