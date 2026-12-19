; BIOS test payload for disk images (.img): the boot sector of a small
; GPT disk image (in the protective MBR's code area, like hybrid images).
; Checks that the drive it was started from (DL) behaves like a hard disk
; holding this image: geometry (08h), extensions (41h), a CHS read (02h),
; a 70-sector extended read crossing the emulation's 64-sector chunks
; (42h), a write read back (43h, 42h), and a read past the image's end
; refused. Markers "MBDISK" + 2 digits are at LBAs 41 and 107 (written by
; nix/test-isos.nix). Reports on the serial port and the screen, then
; halts.
bits 16
org 0x7c00

start:
    cli
    xor ax, ax
    mov ds, ax
    mov es, ax
    mov ss, ax
    mov sp, 0x7c00
    sti
    cld
    mov [drive], dl

    mov al, 'g'              ; geometry: 255 heads, 63 sectors per track
    mov [code], al
    mov ah, 0x08
    mov dl, [drive]
    int 0x13
    jc fail
    cmp dh, 254
    jne fail
    and cl, 0x3f
    cmp cl, 63
    jne fail

    mov byte [code], 'x'     ; extensions present
    mov ah, 0x41
    mov bx, 0x55aa
    mov dl, [drive]
    int 0x13
    jc fail
    cmp bx, 0xaa55
    jne fail

    mov byte [code], 'c'     ; CHS read of LBA 41 (cylinder 0, head 0, sector 42)
    mov ax, 0x0201
    mov cx, 42
    xor dh, dh
    mov dl, [drive]
    mov bx, 0x8000
    int 0x13
    jc fail
    cmp dword [0x8000], 'MBDI'
    jne fail
    cmp word [0x8006], '41'
    jne fail

    mov byte [code], 'e'     ; 70 sectors from LBA 41 to 1000:0
    mov si, dap
    mov ah, 0x42
    mov dl, [drive]
    int 0x13
    jc fail
    push ds
    mov ax, 0x1000
    mov ds, ax
    cmp word [6], '41'
    jne .bad
    cmp word [66 * 512 + 6], '07'   ; LBA 107
.bad:
    pop ds
    jne fail

    mov byte [code], 'w'     ; write LBA 200, read it back
    mov dword [0x8000], 'WRIT'
    mov word [dap + 2], 1
    mov word [dap + 4], 0x8000
    mov word [dap + 6], 0
    mov dword [dap + 8], 200
    mov si, dap
    mov ah, 0x43
    xor al, al
    mov dl, [drive]
    int 0x13
    jc fail
    mov dword [0x8000], 0
    mov si, dap
    mov ah, 0x42
    mov dl, [drive]
    int 0x13
    jc fail
    cmp dword [0x8000], 'WRIT'
    jne fail

    mov byte [code], 'r'     ; past the end (the image is 16 MiB): refused
    mov dword [dap + 8], 32768
    mov si, dap
    mov ah, 0x42
    mov dl, [drive]
    int 0x13
    jnc fail

    mov si, msg_ok
    jmp report
fail:
    mov al, [code]
    mov [msg_fail_code], al
    mov si, msg_fail
report:
    lodsb
    test al, al
    jz done
    mov dx, 0x3f8
    out dx, al
    mov ah, 0x0e
    mov bx, 7
    int 0x10
    jmp report
done:
    cli
    hlt
    jmp done

msg_ok:   db "MB-BIOS-DISK-OK", 13, 10, 0
msg_fail: db "MB-BIOS-DISK-FAIL "
msg_fail_code: db "?", 13, 10, 0

dap:
    db 0x10, 0
    dw 70
    dw 0, 0x1000
    dq 41
drive: db 0
code: db 0

times 440 - ($ - $$) db 0
