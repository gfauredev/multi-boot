/* Memory map (real-mode addresses, identity mapped in long mode):
 *   0x01000-0x03fff  page tables (first GiB, 2 MiB pages)
 *   0x04000-0x07bff  real-mode stack (top 0x7c00)
 *   0x07c00-0x07dff  stage 1 (MBR)
 *   0x08000-0x5ffff  stage 2 (this image, loaded by stage 1)
 *   0x60000-0x6ffff  staging buffer for the El Torito boot image
 *   0x70000-0x7ffff  bounce buffer for BIOS disk I/O
 *   0x80000-0x8ffff  long-mode stack (top 0x90000)
 *   0x100000-        heap
 * Everything real-mode code touches (.text16, .hook) is below 0x10000. */
ENTRY(stage2_entry)
SECTIONS
{
    . = 0x7c00;
    .mbr : { KEEP(*(.mbr)) }

    . = 0x8000;
    __stage2_start = .;
    .text16 : {
        KEEP(*(.text16.entry))
        KEEP(*(.text16 .text16.*))
    }
    .hook ALIGN(16) : {
        __hook_start = .;
        KEEP(*(.hook))
        . = ALIGN(16);
        __hook_end = .;
    }
    .text : { *(.text .text.*) }
    .rodata : { *(.rodata .rodata.*) }
    .data : { *(.data .data.*) *(.got .got.*) }
    . = ALIGN(512);
    __stage2_end = .;
    .bss (NOLOAD) : {
        __bss_start = .;
        *(.bss .bss.*) *(COMMON)
        . = ALIGN(8);
        __bss_end = .;
    }
    /DISCARD/ : { *(.eh_frame*) *(.comment) *(.note*) }
}
ASSERT(SIZEOF(.mbr) <= 424, "stage 1 must fit in 416 bytes (+ 8 bytes of stage 2 location)")
ASSERT(__hook_end <= 0x10000, "real-mode code must stay below 64 KiB")
ASSERT(__bss_end <= 0x60000, "stage 2 too large")
