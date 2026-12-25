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

/* opt-level=s. The Host static area is larger than the peripheral's; keep
 * 6 KiB between _ebss and the stack. The gap is not a measured stack peak. */
ASSERT(_stack_start - _ebss >= 6144, "CH592 Host SRAM gap below 6 KiB");
