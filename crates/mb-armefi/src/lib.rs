//! UEFI applications for 32-bit ARM (`BOOTARM.EFI`).
//!
//! Rust has no `*-unknown-uefi` target for it, so they are built for the
//! bare-metal `armv7a-none-eabi`, as position-independent ELF files, and made
//! PE images the way gnu-efi, GRUB and the Linux kernel do: the PE header
//! below comes first in the file, `armefi.ld` lays the rest out so that file
//! offsets are RVAs, and the entry point applies the ELF relocations itself
//! before calling the `efi_main` of `uefi`'s `#[entry]`. Then
//! `llvm-objcopy -O binary` gives the `.efi` file.
//!
//! Applications name this crate (`use mb_armefi as _;`) to link it. It is
//! empty for every other target.
#![no_std]

#[cfg(all(target_arch = "arm", target_os = "none"))]
core::arch::global_asm!(
    r#"
    .section .pehead, "a"
    .p2align 2
7:
    .ascii "MZ"
    .space 58
    .long 1f - 7b
1:
    .ascii "PE\0\0"
    @ COFF header: ARM/Thumb mixed (what UEFI calls ARM), 3 sections, no
    @ timestamp (reproducible), no symbols.
    .short 0x01c2
    .short 3
    .long 0
    .long 0
    .long 0
    .short 3f - 2f
    @ Executable, no line numbers, no local symbols, 32-bit.
    .short 0x010e
2:  @ Optional header (PE32).
    .short 0x010b
    .byte 0, 0
    .long __pe_text_size
    .long __pe_data_size
    .long 0
    .long __pe_text     @ entry point: _start
    .long __pe_text
    .long __pe_data
    .long 0             @ image base
    .long 4096          @ section alignment
    .long 512           @ file alignment
    .short 0, 0, 0, 0, 0, 0
    .long 0
    .long __pe_end
    .long __pe_text     @ size of the headers
    .long 0
    .short 10           @ EFI application
    .short 0x0100       @ code is never written, data never run (NX)
    .long 0, 0, 0, 0
    .long 0
    .long 6
    .long 0, 0          @ export
    .long 0, 0          @ import
    .long 0, 0          @ resource
    .long 0, 0          @ exception
    .long 0, 0          @ certificate (Secure Boot signature)
    .long __pe_reloc, 12
3:
    .ascii ".text\0\0\0"
    .long __pe_text_size, __pe_text, __pe_text_size, __pe_text
    .long 0, 0, 0
    .long 0x60000020    @ code, executable, readable
    .ascii ".data\0\0\0"
    .long __pe_data_size, __pe_data, __pe_data_size, __pe_data
    .long 0, 0, 0
    .long 0xc0000040    @ initialized data, readable, writable
    .ascii ".reloc\0\0"
    .long __pe_reloc_size, __pe_reloc, __pe_reloc_size, __pe_reloc
    .long 0, 0, 0
    .long 0x42000040    @ initialized data, discardable, readable

    @ Tells the firmware that it may load the image anywhere: one block of
    @ base relocations, all of them "nothing to do".
    .section .pereloc, "a"
    .p2align 2
    .long __pe_data, 12
    .short 0, 0

    @ EFI_STATUS _start(EFI_HANDLE image, EFI_SYSTEM_TABLE *st), ARM state.
    .section .text.start, "ax"
    .arm
    .p2align 2
    .global _start
    .type _start, %function
_start:
    push {{r0, r1, r4, lr}}
    adr r0, 4f
    ldm r0, {{r1, r2, r3}}
    add r2, r2, r0      @ first relocation
    add r3, r3, r0      @ end of the relocations
    add r1, r1, r0      @ where the image is loaded
5:
    cmp r2, r3
    bhs 6f
    ldm r2!, {{r4, r12}}
    and r12, r12, #0xff
    cmp r12, #23        @ R_ARM_RELATIVE
    ldreq r12, [r1, r4]
    addeq r12, r12, r1
    streq r12, [r1, r4]
    b 5b
6:
    pop {{r0, r1, r4, lr}}
    b efi_main
    .p2align 2
4:
    .long __image_base - 4b
    .long __rel_start - 4b
    .long __rel_end - 4b
"#
);
