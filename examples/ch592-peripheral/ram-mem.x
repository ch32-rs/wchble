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

/* opt-level=s. Measured connection frames sum to 4288 bytes; require 6 KiB.
 * build.rs passes this script before link.x. LLD resolves _ebss and
 * _stack_start from link.x when it evaluates the ASSERT. */
ASSERT(_stack_start - _ebss >= 6144, "CH592 peripheral SRAM gap below 6 KiB");
