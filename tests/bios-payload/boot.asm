; BIOS test payload: an El Torito no-emulation boot image. Checks that the
; drive it was started from (DL) behaves like a CD-ROM (INT 13h AX=4B01h
; status packet, 2048-byte sectors through AH=42h: the ISO 9660 primary
; volume descriptor at sector 16, read as part of a multi-chunk transfer),
; prints the first "linux" line of /MBTEST.CFG (the persistence overlay
; patches it), reports on the serial port and the screen, then halts.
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

    mov ax, 0x4b01
    mov si, spec
    mov byte [spec], 0x13
    mov dl, [drive]
    int 0x13
    jc fail_spec
    mov al, [spec + 2]
    cmp al, [drive]
    jne fail_spec

    mov ah, 0x48
    mov si, params
    mov word [params], 0x1a
    mov dl, [drive]
    int 0x13
    jc fail_params
    cmp word [params + 24], 2048
    jne fail_params

    ; 40 sectors from 16: crosses the emulation's 16-sector chunks.
    mov ah, 0x42
    mov si, dap
    mov dl, [drive]
    int 0x13
    jc fail_read
    push ds
    mov ax, 0x1000
    mov ds, ax
    cmp dword [1], 0x30304443 ; "CD00"
    pop ds
    jne fail_read

    call cfg_line
    mov si, msg_ok
    jmp report
fail_spec:
    mov si, msg_spec
    jmp report
fail_params:
    mov si, msg_params
    jmp report
fail_read:
    mov si, msg_read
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

; Prints "MB-BIOS cfg: " and the first line of /MBTEST.CFG holding
; "linux" (from the root directory of the primary volume descriptor at
; 0x1000:0), if any.
cfg_line:
    push ds
    mov ax, 0x1000
    mov ds, ax
    mov eax, [156 + 2]
    pop ds
    call read1
    jc .out
    push ds
    mov ax, 0x2000
    mov ds, ax
    xor bx, bx
.scan:
    movzx ax, byte [bx]
    test ax, ax
    jz .none
    cmp dword [bx + 33], 'MBTE'
    jne .next
    cmp dword [bx + 37], 'ST.C'
    je .found
.next:
    add bx, ax
    cmp bx, 2048 - 40
    jb .scan
.none:
    pop ds
.out:
    ret
.found:
    mov eax, [bx + 2]
    pop ds
    call read1
    jc .out
    push ds
    mov ax, 0x2000
    mov ds, ax
    xor bx, bx
.find:
    cmp dword [bx], 'linu'
    jne .fnext
    cmp byte [bx + 4], 'x'
    je .print
.fnext:
    inc bx
    cmp bx, 2000
    jb .find
    pop ds
    ret
.print:
    pop ds
    mov si, msg_cfg
    call puts
    push ds
    mov ax, 0x2000
    mov ds, ax
.pc:
    mov al, [bx]
    cmp al, 10
    je .eol
    call putc
    inc bx
    cmp bx, 2048
    jb .pc
.eol:
    pop ds
    mov al, 13
    call putc
    mov al, 10
    call putc
    ret

; Reads CD sector EAX to 0x2000:0 (CF on error).
read1:
    mov [dap1 + 8], eax
    mov ah, 0x42
    mov si, dap1
    mov dl, [drive]
    int 0x13
    ret

; Prints the string at DS:SI (serial port only).
puts:
    lodsb
    test al, al
    jz .end
    call putc
    jmp puts
.end:
    ret

putc:
    push dx
    mov dx, 0x3f8
    out dx, al
    pop dx
    ret

msg_cfg:    db "MB-BIOS cfg: ", 0
msg_ok:     db "MB-BIOS-PAYLOAD-OK", 13, 10, 0
msg_spec:   db "MB-BIOS-PAYLOAD-FAIL 4b01", 13, 10, 0
msg_params: db "MB-BIOS-PAYLOAD-FAIL params", 13, 10, 0
msg_read:   db "MB-BIOS-PAYLOAD-FAIL read", 13, 10, 0

align 4
dap:
    db 0x10, 0
    dw 40
    dw 0, 0x1000
    dq 16
dap1:
    db 0x10, 0
    dw 1
    dw 0, 0x2000
    dq 0
drive: db 0
spec: times 0x14 db 0
params: times 0x1e db 0

times 2048 - ($ - $$) db 0
