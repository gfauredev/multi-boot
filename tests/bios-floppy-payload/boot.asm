; BIOS test payload: the boot sector of a 1.44 MB El Torito diskette image
; (floppy emulation). Checks that it was started from drive 0x00 with a
; diskette's answers (INT 13h AH=08h type and geometry, AH=15h, the
; equipment word), CHS reads off the second head (each sector of the image
; starts with its LBA as a dword), that writes are refused, then reports on
; the serial port and the screen and halts.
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
    mov si, msg_drive
    test dl, dl
    jnz report

    ; AH=08h: 1.44 MB diskette, 80 cylinders, 2 heads, 18 sectors.
    mov si, msg_geom
    mov ah, 0x08
    xor dl, dl
    int 0x13
    jc report
    cmp bl, 4
    jne report
    cmp cx, 0x4f12
    jne report
    cmp dh, 1
    jne report
    xor ax, ax
    mov es, ax

    ; AH=15h: a diskette (AH=01h or 02h), not a fixed disk.
    mov si, msg_type
    mov ah, 0x15
    xor dl, dl
    int 0x13
    jc report
    cmp ah, 0x01
    je .type_ok
    cmp ah, 0x02
    jne report
.type_ok:

    ; INT 11h: a diskette drive installed.
    mov si, msg_equip
    int 0x11
    test al, 1
    jz report

    ; AH=02h: 2 sectors from cylinder 1, head 1, sector 17: LBAs 70 and 71.
    mov si, msg_read
    mov ax, 0x0202
    mov cx, 0x0111
    mov dx, 0x0100
    mov bx, 0x8000
    int 0x13
    jc report
    cmp dword [0x8000], 70
    jne report
    cmp dword [0x8200], 71
    jne report

    ; AH=03h: write-protected.
    mov si, msg_write
    mov ax, 0x0301
    mov cx, 0x0001
    xor dx, dx
    mov bx, 0x8000
    int 0x13
    jnc report
    cmp ah, 0x03
    jne report

    mov si, msg_ok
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

msg_ok:    db "MB-FLOPPY-PAYLOAD-OK", 13, 10, 0
msg_drive: db "MB-FLOPPY-PAYLOAD-FAIL drive", 13, 10, 0
msg_geom:  db "MB-FLOPPY-PAYLOAD-FAIL geometry", 13, 10, 0
msg_type:  db "MB-FLOPPY-PAYLOAD-FAIL type", 13, 10, 0
msg_equip: db "MB-FLOPPY-PAYLOAD-FAIL equipment", 13, 10, 0
msg_read:  db "MB-FLOPPY-PAYLOAD-FAIL read", 13, 10, 0
msg_write: db "MB-FLOPPY-PAYLOAD-FAIL write", 13, 10, 0

times 510 - ($ - $$) db 0
dw 0xaa55
