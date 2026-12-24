//! The parts that must be assembly: the MBR boot code (stage 1), the
//! switch from real mode to 32-bit protected mode, the real-mode BIOS call
//! trampoline and the resident INT 13h hook that presents the ISO as a CD-ROM drive.
//!
//! Real-mode code lives below 64 KiB, so segment 0 reaches it with the
//! offsets the linker gives (see `link.ld`).
use core::arch::global_asm;

/// Byte offsets of [`crate::bios::Regs`] fields, for the trampoline.
pub const REGS_SIZE: usize = 36;

// ---------------------------------------------------------------- stage 1
//
// The BIOS loads sector 0 at 0x7c00 and jumps to it with DL = boot drive.
// Stage 1 loads `count` sectors from LBA `lba` (both patched by the host
// tool at byte 416 of the MBR) to 0x8000 with INT 13h extensions, then
// jumps there with DL unchanged. Bytes 424..440 belong to the partition
// window marker, 440..512 to the partition table.
global_asm!(
    r#"
    .section .mbr, "awx"
    .code16
    .global mbr_start
mbr_start:
    cli
    xor ax, ax
    mov ds, ax
    mov es, ax
    mov ss, ax
    mov sp, 0x7c00
    .byte 0xea
    .word mbr_go
    .word 0
mbr_go:
    sti
    cld
    mov byte ptr [mbr_drive], dl
    mov eax, dword ptr [mbr_lba]
    mov dword ptr [mbr_dap_lba], eax
    mov ah, 0x41
    mov bx, 0x55aa
    int 0x13
    jc mbr_fail
    cmp bx, 0xaa55
    jne mbr_fail
mbr_read:
    mov cx, word ptr [mbr_count]
    test cx, cx
    jz mbr_done
    cmp cx, 32
    jbe 1f
    mov cx, 32
1:
    mov word ptr [mbr_dap_count], cx
    mov si, offset mbr_dap
    mov dl, byte ptr [mbr_drive]
    mov ah, 0x42
    int 0x13
    jc mbr_fail
    mov cx, word ptr [mbr_dap_count]
    sub word ptr [mbr_count], cx
    movzx ecx, cx
    add dword ptr [mbr_dap_lba], ecx
    shl cx, 5
    add word ptr [mbr_dap_seg], cx
    jmp mbr_read
mbr_done:
    mov dl, byte ptr [mbr_drive]
    .byte 0xea
    .word 0x8000
    .word 0
mbr_fail:
    mov si, offset mbr_msg
2:
    lodsb
    test al, al
    jz 3f
    mov ah, 0x0e
    mov bx, 7
    int 0x10
    jmp 2b
3:
    hlt
    jmp 3b
mbr_msg:
    .asciz "multiboot: cannot load stage 2"
    .p2align 2
mbr_dap:
    .byte 0x10, 0
mbr_dap_count:
    .word 0
mbr_dap_off:
    .word 0
mbr_dap_seg:
    .word 0x0800
mbr_dap_lba:
    .quad 0
mbr_drive:
    .byte 0
    .org 416
    .global mbr_lba
mbr_lba:
    .long 64
    .global mbr_count
mbr_count:
    .word 0
    .word 0
"#
);

// ----------------------------------------------------- stage 2 entry (16 -> 32)
global_asm!(
    r#"
    .section .text16.entry, "awx"
    .code16
    .global stage2_entry
stage2_entry:
    cli
    cld
    xor ax, ax
    mov ds, ax
    mov es, ax
    mov ss, ax
    mov sp, 0x7c00
    mov byte ptr [boot_drive], dl

    # A20 (fast gate; the BIOS call as well, for machines without it).
    mov ax, 0x2401
    int 0x15
    cli
    cld
    in al, 0x92
    or al, 2
    and al, 0xfe
    out 0x92, al

    # Flat 32-bit protected mode without paging: any x86 CPU from the
    # Pentium on, 64-bit ones included. The FPU is made usable (EM and TS
    # clear): i586 code moves 64-bit values with it.
    lgdt [gdt_ptr]
    mov eax, cr0
    and eax, 0xfffffff3
    or eax, 1
    mov cr0, eax
    .byte 0x66, 0xea
    .long pm_entry
    .word 0x08

    .code32
pm_entry:
    mov ax, 0x10
    mov ds, ax
    mov es, ax
    mov ss, ax
    mov fs, ax
    mov gs, ax
    mov esp, 0x90000
    fninit
    mov edi, offset __bss_start
    mov ecx, offset __bss_end
    sub ecx, edi
    xor eax, eax
    rep stosb
    movzx eax, byte ptr [boot_drive]
    # cdecl: the stack aligned to 16 bytes at the call.
    sub esp, 12
    push eax
    call bios_main
5:
    hlt
    jmp 5b

    .p2align 3
gdt:
    .quad 0
    # 0x08, 0x10: flat 32-bit code and data.
    .quad 0x00cf9a000000ffff
    .quad 0x00cf92000000ffff
    # 0x18, 0x20: 16-bit code and data, on the way to real mode.
    .quad 0x00009a000000ffff
    .quad 0x000092000000ffff
gdt_end:
gdt_ptr:
    .word gdt_end - gdt - 1
    .long gdt
rm_idt_ptr:
    .word 0x3ff
    .long 0
    .global boot_drive
boot_drive:
    .byte 0
"#
);

// ------------------------------------------------- real-mode call trampoline
//
// `real_int()`: switches to real mode, loads the registers from `rm_regs`,
// executes `int N` (N patched at `rm_int_insn + 1`), stores the registers
// and flags back, returns to protected mode.
global_asm!(
    r#"
    .section .text16, "awx"
    .set R_EAX, 0
    .set R_EBX, 4
    .set R_ECX, 8
    .set R_EDX, 12
    .set R_ESI, 16
    .set R_EDI, 20
    .set R_EBP, 24
    .set R_EFLAGS, 28
    .set R_DS, 32
    .set R_ES, 34

    .p2align 3
    .global rm_regs
rm_regs:
    .space 36
saved_esp:
    .long 0

    .code32
    .global real_int
real_int:
    push ebx
    push ebp
    push esi
    push edi
    mov dword ptr [saved_esp], esp
    .byte 0xea
    .long rm_pm16
    .word 0x18

    .code16
rm_pm16:
    mov ax, 0x20
    mov ds, ax
    mov es, ax
    mov ss, ax
    mov fs, ax
    mov gs, ax
    mov eax, cr0
    and eax, 0xfffffffe
    mov cr0, eax
    .byte 0xea
    .word rm_real
    .word 0
rm_real:
    xor ax, ax
    mov ds, ax
    mov ss, ax
    mov fs, ax
    mov gs, ax
    mov esp, 0x7c00
    lidt [rm_idt_ptr]
    mov ax, word ptr [rm_regs + R_ES]
    mov es, ax
    mov eax, dword ptr [rm_regs + R_EAX]
    mov ebx, dword ptr [rm_regs + R_EBX]
    mov ecx, dword ptr [rm_regs + R_ECX]
    mov edx, dword ptr [rm_regs + R_EDX]
    mov esi, dword ptr [rm_regs + R_ESI]
    mov edi, dword ptr [rm_regs + R_EDI]
    mov ebp, dword ptr [rm_regs + R_EBP]
    push word ptr [rm_regs + R_DS]
    pop ds
    sti
    .global rm_int_insn
rm_int_insn:
    int 0x00
    pushfd
    cli
    cld
    push ds
    push eax
    xor ax, ax
    mov ds, ax
    pop eax
    mov dword ptr [rm_regs + R_EAX], eax
    pop ax
    mov word ptr [rm_regs + R_DS], ax
    pop eax
    mov dword ptr [rm_regs + R_EFLAGS], eax
    mov dword ptr [rm_regs + R_EBX], ebx
    mov dword ptr [rm_regs + R_ECX], ecx
    mov dword ptr [rm_regs + R_EDX], edx
    mov dword ptr [rm_regs + R_ESI], esi
    mov dword ptr [rm_regs + R_EDI], edi
    mov dword ptr [rm_regs + R_EBP], ebp
    mov ax, es
    mov word ptr [rm_regs + R_ES], ax

    lgdt [gdt_ptr]
    mov eax, cr0
    or eax, 1
    mov cr0, eax
    .byte 0x66, 0xea
    .long rm_back32
    .word 0x08

    .code32
rm_back32:
    mov ax, 0x10
    mov ds, ax
    mov es, ax
    mov ss, ax
    mov fs, ax
    mov gs, ax
    mov esp, dword ptr [saved_esp]
    pop edi
    pop esi
    pop ebp
    pop ebx
    ret
"#
);

// ----------------------------------------------------------- memory functions
//
// What the compiler calls for copies, fills and comparisons: the target has
// a C library to provide them, this loader has none. And `_Unwind_Resume`,
// which the precompiled `alloc` names but never reaches: panics abort.
global_asm!(
    r#"
    .section .text.mem, "ax"
    .code32
    .global memcpy, memmove, memset, memcmp, bcmp, _Unwind_Resume
_Unwind_Resume:
    hlt
    jmp _Unwind_Resume
memmove:
    mov eax, dword ptr [esp + 4]
    sub eax, dword ptr [esp + 8]
    cmp eax, dword ptr [esp + 12]
    jae memcpy
    # The destination starts inside the source: backwards.
    push edi
    push esi
    mov edi, dword ptr [esp + 12]
    mov esi, dword ptr [esp + 16]
    mov ecx, dword ptr [esp + 20]
    mov eax, edi
    lea edi, [edi + ecx - 1]
    lea esi, [esi + ecx - 1]
    std
    rep movsb
    cld
    pop esi
    pop edi
    ret
memcpy:
    push edi
    push esi
    mov edi, dword ptr [esp + 12]
    mov esi, dword ptr [esp + 16]
    mov edx, dword ptr [esp + 20]
    mov eax, edi
    mov ecx, edx
    shr ecx, 2
    rep movsd
    mov ecx, edx
    and ecx, 3
    rep movsb
    pop esi
    pop edi
    ret
memset:
    push edi
    mov edi, dword ptr [esp + 8]
    movzx eax, byte ptr [esp + 12]
    imul eax, eax, 0x01010101
    mov edx, dword ptr [esp + 16]
    mov ecx, edx
    shr ecx, 2
    rep stosd
    mov ecx, edx
    and ecx, 3
    rep stosb
    pop edi
    mov eax, dword ptr [esp + 4]
    ret
memcmp:
bcmp:
    push edi
    push esi
    mov esi, dword ptr [esp + 12]
    mov edi, dword ptr [esp + 16]
    mov ecx, dword ptr [esp + 20]
    xor eax, eax
    # Equal (ZF set) for an empty comparison.
    cmp eax, eax
    repe cmpsb
    je 1f
    movzx eax, byte ptr [esi - 1]
    movzx edx, byte ptr [edi - 1]
    sub eax, edx
1:
    pop esi
    pop edi
    ret
"#
);

// ------------------------------------------------------------- INT 13h hook
//
// Copied to the top of conventional memory (which is shrunk accordingly)
// and run with CS = (copy - __hook_start) / 16, so label addresses are the
// right offsets. Drive `hook_cd` is a no-emulation El Torito CD-ROM whose
// 2048-byte sectors map to the ISO's 512-byte sectors on `hook_disk`
// (`hook_mode` 0), or a hard disk whose sectors map to a disk image's
// (`hook_mode` 1: the image replaces the stick's drive number, or is an El
// Torito floppy image as drive 0 when `hook_floppy` is its diskette type:
// read-only when `hook_ro`, `hook_heads` x `hook_spt` geometry); other
// drives go to the previous handler. CD reads then get the overlay's
// sectors (persistence): `hook_ovl_count` CD sector numbers (u32) at
// `hook_ovl_seg`:0, their 2048-byte contents at `hook_ovl_data` + 128 * i.
global_asm!(
    r#"
    .section .hook, "awx"
    .code16
    .global hook_old13, hook_cd, hook_disk, hook_iso_lba, hook_iso_sectors, hook_base_sectors
    .global hook_swap_a, hook_swap_b
    .global hook_mode, hook_geom_cx, hook_cyls, hook_ndrives
    .global hook_heads, hook_spt, hook_floppy, hook_ro
    .global hook_spec, hook_int13, hook_launch, hook_saved_vec, hook_vec_no
    .global hook_img_seg, hook_img_len, hook_load_seg, hook_jmp_off, hook_jmp_seg
    .global hook_ovl_count, hook_ovl_seg, hook_ovl_data
hook_old13:
    .long 0
hook_cd:
    .byte 0xe0
hook_disk:
    .byte 0x80
hook_errcode:
    .byte 0
    .byte 0
hook_swap_a:
    .byte 0
hook_swap_b:
    .byte 0
hook_swap_fn:
    .byte 0
hook_swap_dl:
    .byte 0
hook_mode:
    .byte 0
hook_ndrives:
    .byte 0
hook_geom_cx:
    .word 0
hook_cyls:
    .long 0
hook_heads:
    .long 255
hook_spt:
    .long 63
hook_floppy:
    .byte 0
hook_ro:
    .byte 0
d_op:
    .byte 0
    .byte 0
d_count:
    .word 0
d_off:
    .word 0
d_seg:
    .word 0
    .p2align 3
d_lba:
    .quad 0
hook_iso_lba:
    .quad 0
hook_iso_sectors:
    .quad 0
hook_base_sectors:
    .quad 0
hook_spec:
    .space 20
hook_saved_vec:
    .long 0
hook_vec_no:
    .word 0
hook_img_seg:
    .word 0
hook_img_len:
    .word 0
hook_load_seg:
    .word 0
hook_jmp_off:
    .word 0
hook_jmp_seg:
    .word 0
hook_ovl_count:
    .word 0
hook_ovl_seg:
    .word 0
hook_ovl_data:
    .word 0
r_off:
    .word 0
r_seg:
    .word 0
    .p2align 2
r_lba:
    .long 0
r_count:
    .long 0
hook_dap:
    .byte 0x10, 0
hook_dap_count:
    .word 0
hook_dap_off:
    .word 0
hook_dap_seg:
    .word 0
hook_dap_lba:
    .quad 0

hook_int13:
    cmp dl, byte ptr cs:[hook_cd]
    je 1f
    cmp dl, 0x80
    jb 4f
    cmp dl, byte ptr cs:[hook_swap_a]
    je 5f
    cmp dl, byte ptr cs:[hook_swap_b]
    je 6f
4:
    .byte 0x2e, 0xff, 0x2e # jmp far cs:[hook_old13]
    .word hook_old13
    // Drives hook_swap_a and hook_swap_b trade numbers (0: no swap), for
    // Windows Setup (see boot.rs). DL comes back as the caller's number,
    // except where it is a result (AH=08h: drive count, AH=15h: size).
5:
    mov byte ptr cs:[hook_swap_dl], dl
    mov dl, byte ptr cs:[hook_swap_b]
    jmp 7f
6:
    mov byte ptr cs:[hook_swap_dl], dl
    mov dl, byte ptr cs:[hook_swap_a]
7:
    mov byte ptr cs:[hook_swap_fn], ah
    pushf
    .byte 0x2e, 0xff, 0x1e # call far cs:[hook_old13]
    .word hook_old13
    pushf
    cmp byte ptr cs:[hook_swap_fn], 0x08
    je 8f
    cmp byte ptr cs:[hook_swap_fn], 0x15
    je 8f
    mov dl, byte ptr cs:[hook_swap_dl]
8:
    popf
    sti
    .byte 0xca, 0x02, 0x00 # retf 2 (16-bit; LLVM emits the 32-bit form)
1:
    cmp byte ptr cs:[hook_mode], 0
    jne d_dispatch
    cmp ah, 0x42
    je h_read
    cmp ah, 0x41
    je h_check
    cmp ah, 0x48
    je h_params
    cmp ah, 0x4b
    je h_eltorito
    cmp ah, 0x00
    je h_ok
    cmp ah, 0x01
    je h_ok
    cmp ah, 0x0d
    je h_ok
    cmp ah, 0x10
    je h_ok
    cmp ah, 0x11
    je h_ok
    mov ah, 0x01
h_err:
    stc
    sti
    .byte 0xca, 0x02, 0x00 # retf 2 (16-bit; LLVM emits the 32-bit form)
h_ok:
    xor ah, ah
    clc
    sti
    .byte 0xca, 0x02, 0x00 # retf 2 (16-bit; LLVM emits the 32-bit form)

h_check:
    cmp bx, 0x55aa
    jne h_ok_err1
    mov bx, 0xaa55
    mov ah, 0x30
    mov cx, 0x0001
    clc
    sti
    .byte 0xca, 0x02, 0x00 # retf 2 (16-bit; LLVM emits the 32-bit form)
h_ok_err1:
    mov ah, 0x01
    jmp h_err

h_params:
    push eax
    mov word ptr [si], 0x1a
    mov word ptr [si + 2], 0x0004
    xor eax, eax
    mov dword ptr [si + 4], eax
    mov dword ptr [si + 8], eax
    mov dword ptr [si + 12], eax
    mov eax, dword ptr cs:[hook_iso_sectors]
    mov dword ptr [si + 16], eax
    mov eax, dword ptr cs:[hook_iso_sectors + 4]
    mov dword ptr [si + 20], eax
    mov word ptr [si + 24], 2048
    pop eax
    jmp h_ok

h_eltorito:
    push cx
    push si
    push di
    push es
    push ds
    push ds
    pop es
    mov di, si
    push cs
    pop ds
    mov si, offset hook_spec
    mov cx, 0x13
    cld
    rep movsb
    pop ds
    pop es
    pop di
    pop si
    pop cx
    jmp h_ok

h_read:
    pushad
    push ds
    push es
    mov cx, word ptr [si + 2]
    mov bx, word ptr [si + 4]
    mov dx, word ptr [si + 6]
    mov eax, dword ptr [si + 8]
    mov ebp, dword ptr [si + 12]
    push cs
    pop ds
    mov di, bx
    shr di, 4
    add dx, di
    and bx, 0x000f
    mov esi, eax
    mov edi, ebp
    movzx ebp, cx
    add esi, ebp
    adc edi, 0
    jc h_read_range
    cmp edi, dword ptr [hook_iso_sectors + 4]
    ja h_read_range
    jb 10f
    cmp esi, dword ptr [hook_iso_sectors]
    ja h_read_range
10:
    mov word ptr [r_off], bx
    mov word ptr [r_seg], dx
    mov dword ptr [r_lba], eax
    mov dword ptr [r_count], ebp
2:
    test cx, cx
    jz h_read_patch
    mov di, cx
    cmp di, 16
    jbe 3f
    mov di, 16
3:
    cmp dword ptr [hook_base_sectors + 4], 0
    jne 31f
    mov esi, dword ptr [hook_base_sectors]
    cmp eax, esi
    jae h_read_zero
    sub esi, eax
    movzx ebp, di
    cmp esi, ebp
    jae 31f
    mov di, si
31:
    mov word ptr [hook_dap_off], bx
    mov word ptr [hook_dap_seg], dx
    mov si, di
    shl si, 2
    mov word ptr [hook_dap_count], si
    push eax
    push edx
    xor edx, edx
    shld edx, eax, 2
    shl eax, 2
    add eax, dword ptr [hook_iso_lba]
    adc edx, dword ptr [hook_iso_lba + 4]
    mov dword ptr [hook_dap_lba], eax
    mov dword ptr [hook_dap_lba + 4], edx
    pop edx
    pop eax
    push eax
    push bx
    push cx
    push dx
    push di
    mov si, offset hook_dap
    mov dl, byte ptr [hook_disk]
    mov ah, 0x42
    pushf
    .byte 0xff, 0x1e
    .word hook_old13
    pop di
    pop dx
    pop cx
    pop bx
    pop eax
    jc h_read_fail
    push cs
    pop ds
h_read_next:
    movzx esi, di
    add eax, esi
    sub cx, di
    shl di, 7
    add dx, di
    jmp 2b
h_read_zero:
    push es
    push di
    push cx
    push eax
    mov es, dx
    mov cx, di
    shl cx, 9
    mov di, bx
    xor eax, eax
    cld
    rep stosd
    pop eax
    pop cx
    pop di
    pop es
    jmp h_read_next
    // The overlay's sectors in the request replace what was read.
h_read_patch:
    mov cx, word ptr cs:[hook_ovl_count]
    xor ebx, ebx
p_loop:
    cmp bx, cx
    jae h_read_done
    mov ax, word ptr cs:[hook_ovl_seg]
    mov ds, ax
    mov eax, dword ptr [4*ebx]
    sub eax, dword ptr cs:[r_lba]
    cmp eax, dword ptr cs:[r_count]
    jae p_next
    shl eax, 7
    add ax, word ptr cs:[r_seg]
    mov es, ax
    mov di, word ptr cs:[r_off]
    mov ax, bx
    shl ax, 7
    add ax, word ptr cs:[hook_ovl_data]
    mov ds, ax
    xor si, si
    push cx
    mov cx, 512
    cld
    rep movsd
    pop cx
p_next:
    inc bx
    jmp p_loop
h_read_done:
    pop es
    pop ds
    popad
    jmp h_ok
h_read_range:
    mov ah, 0x04
h_read_fail:
    push cs
    pop ds
    mov byte ptr [hook_errcode], ah
    pop es
    pop ds
    popad
    mov ah, byte ptr cs:[hook_errcode]
    jmp h_err

# Hard disk emulation (hook_mode 1): hook_iso_lba / hook_iso_sectors are
# the image's first sector and size in 512-byte sectors.
d_dispatch:
    cmp ah, 0x02
    je d_chs
    cmp ah, 0x03
    je d_chs
    cmp ah, 0x42
    je d_ext
    cmp ah, 0x43
    je d_ext
    cmp ah, 0x41
    je h_check
    cmp ah, 0x48
    je d_params
    cmp ah, 0x08
    je d_geom
    cmp ah, 0x15
    je d_type
    cmp ah, 0x00
    je h_ok
    cmp ah, 0x01
    je h_ok
    cmp ah, 0x04
    je h_ok
    cmp ah, 0x0c
    je h_ok
    cmp ah, 0x0d
    je h_ok
    cmp ah, 0x10
    je h_ok
    cmp ah, 0x11
    je h_ok
    cmp ah, 0x44
    je h_ok
    cmp ah, 0x47
    je h_ok
    # Diskette change line, media type: never changes.
    cmp ah, 0x16
    je h_ok
    cmp ah, 0x17
    je h_ok
    cmp ah, 0x18
    je h_ok
    mov ah, 0x01
    jmp h_err

# AH=08h: CX = cylinders/sectors as computed by boot.rs, DH the last head;
# a diskette also gives its type (BL) and parameter table (ES:DI, INT 1Eh's).
d_geom:
    mov cx, word ptr cs:[hook_geom_cx]
    mov dh, byte ptr cs:[hook_heads]
    dec dh
    mov dl, byte ptr cs:[hook_ndrives]
    cmp byte ptr cs:[hook_floppy], 0
    je h_ok
    mov bl, byte ptr cs:[hook_floppy]
    xor bh, bh
    xor di, di
    mov es, di
    les di, dword ptr es:[0x78]
    mov al, 0
    jmp h_ok

# AH=15h: fixed disk, CX:DX sectors; a diskette without change line.
d_type:
    cmp byte ptr cs:[hook_floppy], 0
    je 31f
    mov ah, 0x01
    clc
    sti
    .byte 0xca, 0x02, 0x00 # retf 2
31:
    mov dx, word ptr cs:[hook_iso_sectors]
    mov cx, word ptr cs:[hook_iso_sectors + 2]
    mov ah, 0x03
    clc
    sti
    .byte 0xca, 0x02, 0x00 # retf 2

d_params:
    push eax
    mov word ptr [si], 0x1a
    mov word ptr [si + 2], 0
    mov eax, dword ptr cs:[hook_cyls]
    mov dword ptr [si + 4], eax
    mov eax, dword ptr cs:[hook_heads]
    mov dword ptr [si + 8], eax
    mov eax, dword ptr cs:[hook_spt]
    mov dword ptr [si + 12], eax
    mov eax, dword ptr cs:[hook_iso_sectors]
    mov dword ptr [si + 16], eax
    mov eax, dword ptr cs:[hook_iso_sectors + 4]
    mov dword ptr [si + 20], eax
    mov word ptr [si + 24], 512
    pop eax
    jmp h_ok

# AH=02h/03h: AL sectors at CHS (CH, CL, DH) to/from ES:BX.
d_chs:
    pushad
    push ds
    push es
    push cs
    pop ds
    add ah, 0x40
    mov byte ptr [d_op], ah
    movzx di, al
    mov word ptr [d_count], di
    mov word ptr [d_off], bx
    mov word ptr [d_seg], es
    movzx eax, ch
    movzx edi, cl
    and di, 0xc0
    shl di, 2
    or ax, di
    imul eax, dword ptr [hook_heads]
    movzx edi, dh
    add eax, edi
    imul eax, dword ptr [hook_spt]
    movzx edi, cl
    and di, 0x3f
    jz d_chs_bad
    dec di
    add eax, edi
    mov dword ptr [d_lba], eax
    mov dword ptr [d_lba + 4], 0
    call d_xfer
    jc d_fail
    pop es
    pop ds
    popad
    jmp h_ok
d_chs_bad:
    mov ah, 0x01
    jmp d_fail_ah

# AH=42h/43h: the caller's address packet at DS:SI.
d_ext:
    pushad
    push ds
    push es
    mov cx, word ptr [si + 2]
    mov bx, word ptr [si + 4]
    mov dx, word ptr [si + 6]
    mov edi, dword ptr [si + 8]
    mov ebp, dword ptr [si + 12]
    push cs
    pop ds
    mov byte ptr [d_op], ah
    mov word ptr [d_count], cx
    mov word ptr [d_off], bx
    mov word ptr [d_seg], dx
    mov dword ptr [d_lba], edi
    mov dword ptr [d_lba + 4], ebp
    call d_xfer
    jc d_fail
    pop es
    pop ds
    popad
    jmp h_ok
d_fail:
d_fail_ah:
    mov byte ptr cs:[hook_errcode], ah
    pop es
    pop ds
    popad
    mov ah, byte ptr cs:[hook_errcode]
    jmp h_err

# Transfers d_count sectors at image sector d_lba to/from d_seg:d_off with
# operation d_op (42h/43h), 64 sectors at a time; DS = CS. CF and AH: status.
d_xfer:
    cmp byte ptr [d_op], 0x43
    jne 23f
    cmp byte ptr [hook_ro], 0
    je 23f
    mov ah, 0x03
    stc
    ret
23:
    mov ax, word ptr [d_off]
    mov cx, ax
    shr cx, 4
    add word ptr [d_seg], cx
    and ax, 0x000f
    mov word ptr [d_off], ax
    mov eax, dword ptr [d_lba]
    mov edx, dword ptr [d_lba + 4]
    movzx ecx, word ptr [d_count]
    add eax, ecx
    adc edx, 0
    jc d_xfer_range
    cmp edx, dword ptr [hook_iso_sectors + 4]
    ja d_xfer_range
    jb 21f
    cmp eax, dword ptr [hook_iso_sectors]
    ja d_xfer_range
21:
    cmp word ptr [d_count], 0
    je d_xfer_ok
    mov cx, word ptr [d_count]
    cmp cx, 64
    jbe 22f
    mov cx, 64
22:
    mov word ptr [hook_dap_count], cx
    mov ax, word ptr [d_off]
    mov word ptr [hook_dap_off], ax
    mov ax, word ptr [d_seg]
    mov word ptr [hook_dap_seg], ax
    mov eax, dword ptr [d_lba]
    mov edx, dword ptr [d_lba + 4]
    add eax, dword ptr [hook_iso_lba]
    adc edx, dword ptr [hook_iso_lba + 4]
    mov dword ptr [hook_dap_lba], eax
    mov dword ptr [hook_dap_lba + 4], edx
    push cx
    mov si, offset hook_dap
    mov dl, byte ptr [hook_disk]
    mov ah, byte ptr [d_op]
    xor al, al
    pushf
    .byte 0xff, 0x1e # call far [hook_old13]
    .word hook_old13
    pop cx
    push cs
    pop ds
    jc d_xfer_err
    movzx eax, cx
    add dword ptr [d_lba], eax
    adc dword ptr [d_lba + 4], 0
    sub word ptr [d_count], cx
    shl cx, 5
    add word ptr [d_seg], cx
    jmp 21b
d_xfer_ok:
    clc
    ret
d_xfer_range:
    mov ah, 0x04
d_xfer_err:
    stc
    ret

# Entered through a borrowed interrupt vector from the trampoline: restores
# the vector, copies the boot image to its load segment and jumps to it.
hook_launch:
    cli
    cld
    xor ax, ax
    mov es, ax
    mov bx, word ptr cs:[hook_vec_no]
    shl bx, 2
    mov eax, dword ptr cs:[hook_saved_vec]
    mov dword ptr es:[bx], eax
    mov cx, word ptr cs:[hook_img_len]
    mov ax, word ptr cs:[hook_img_seg]
    mov ds, ax
    xor si, si
    mov ax, word ptr cs:[hook_load_seg]
    mov es, ax
    xor di, di
    rep movsb
    xor ax, ax
    mov ds, ax
    mov es, ax
    mov ss, ax
    mov sp, 0x7c00
    mov dl, byte ptr cs:[hook_cd]
    push word ptr cs:[hook_jmp_seg]
    push word ptr cs:[hook_jmp_off]
    sti
    .byte 0xcb # retf (16-bit)
"#
);
