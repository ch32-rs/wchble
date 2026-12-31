/* Compiler-generated PDU copies are on the same deadline as the radio code.
 * Extend qingke-rt's contiguous startup copy, rather than override memcpy. */
SECTIONS
{
    .highcode_mem : ALIGN(4)
    {
        *(.text.memcpy .text.memset)
        *(.text.*compiler_builtins*3mem6memcpy* .text.*compiler_builtins*3mem6memset*)
        . = ALIGN(4);
        _highcode_vma_end = .;
    } >RAM AT>FLASH
}
INSERT AFTER .highcode;

/* Leave space for the pinned Host future and nested HCI dispatch.
 * Recheck emitted stack frames and the painted stack after profile changes. */
ASSERT(_stack_start - _ebss >= 12288, "CH592 Host SRAM gap below 12288 bytes");
