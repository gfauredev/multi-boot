/* A UEFI application for 32-bit ARM as an ELF file whose flat copy
 * (`objcopy -O binary`) is a PE image: linked at 0, so that every address is
 * an RVA and a file offset. The header is in src/lib.rs. Code and constants
 * are never written: only .data holds addresses to relocate. */
ENTRY(_start)
SECTIONS
{
    . = 0;
    .pehead : { __image_base = .; KEEP(*(.pehead)) }
    . = ALIGN(4096);
    __pe_text = ABSOLUTE(.);
    .text : { *(.text.start) *(.text .text.*) }
    .rodata : { *(.rodata .rodata.*) *(.sbat) }
    .rel.dyn : { __rel_start = .; *(.rel.dyn) __rel_end = .; }
    .dynsym : { *(.dynsym) }
    .dynstr : { *(.dynstr) }
    .hash : { *(.hash) }
    .gnu.hash : { *(.gnu.hash) }
    . = ALIGN(4096);
    __pe_data = ABSOLUTE(.);
    .dynamic : { *(.dynamic) }
    .data : {
        *(.data.rel.ro .data.rel.ro.*)
        *(.got .got.*)
        *(.data .data.*)
        /* Few bytes (the heap is the firmware's): zeros in the file. */
        *(.bss .bss.*) *(COMMON)
        . = ALIGN(4096);
    }
    __pe_reloc = ABSOLUTE(.);
    .pereloc : { KEEP(*(.pereloc)) . = ALIGN(4096); }
    __pe_end = ABSOLUTE(.);
    __pe_text_size = ABSOLUTE(__pe_data - __pe_text);
    __pe_data_size = ABSOLUTE(__pe_reloc - __pe_data);
    __pe_reloc_size = ABSOLUTE(__pe_end - __pe_reloc);
    /DISCARD/ : { *(.ARM.exidx*) *(.ARM.extab*) *(.eh_frame*) *(.interp) *(.comment) *(.note*) }
}
ASSERT(SIZEOF(.pehead) <= 4096, "PE header too large")
ASSERT(_start == __pe_text, "the entry point must come first")
