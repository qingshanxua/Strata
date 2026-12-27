# Strata generic BIOS/EDD stage 0 for 512-byte MBR images.
# Copy our entire sector before reading the volume boot sector. Never write
# to media. Only transfer control to a single active primary partition.
# GNU as --32 active.s -o active.o
# objcopy -j .text -O binary active.o active.bin
.code16
.intel_syntax noprefix
.text
start:
    cli
    xor ax, ax
    mov ss, ax
    mov sp, 0x7c00
    mov ds, ax
    mov es, ax
    cld
    mov si, sp
    mov di, 0x600
    mov cx, 256
    rep movsw
    ljmp 0, (0x600 + moved - start)
moved:
    sti
    mov byte ptr [0x600+drive-start], dl
    mov si, 0x7be
    xor bp, bp
    mov cx, 4
walk:
    cmp byte ptr [si], 0
    je next
    cmp byte ptr [si], 0x80
    jne invalid
    test bp, bp
    jnz invalid
    cmp byte ptr [si+4], 0
    je invalid
    cmp byte ptr [si+4], 0xee
    je invalid
    cmp dword ptr [si+12], 0
    je invalid
    mov eax, [si+8]
    test eax, eax
    jz invalid
    mov dword ptr [0x600+packet+8-start], eax
    mov bp, si
next:
    add si, 16
    loop walk
    test bp, bp
    jz invalid
    mov word ptr [0x600+part-start], bp
    mov ah, 0x41
    mov bx, 0x55aa
    stc
    int 0x13
    jc io
    cmp bx, 0xaa55
    jne io
    test cl, 1
    jz io
    mov dl, byte ptr [0x600+drive-start]
    mov si, (0x600+packet-start)
    mov ah, 0x42
    stc
    int 0x13
    jc io
    xor ax, ax
    mov ds, ax
    mov es, ax
    cmp word ptr [0x7dfe], 0xaa55
    jne invalid
    mov dl, byte ptr [0x600+drive-start]
    mov si, word ptr [0x600+part-start]
    cld
    ljmp 0, 0x7c00
invalid:
    mov si, (0x600+msg_bad-start)
    jmp output
io:
    mov si, (0x600+msg_io-start)
output:
    cld
    lodsb
    test al, al
    jz stop
    mov bx, 7
    mov ah, 0x0e
    int 0x10
    jmp output
stop:
    int 0x18
    cli
halt:
    hlt
    jmp halt
.align 4
packet:
    .byte 16,0
    .word 1,0x7c00,0
    .quad 0
drive: .byte 0
part: .word 0
msg_bad: .asciz "Strata: check active partition and VBR"
msg_io: .asciz "Strata: BIOS EDD read unavailable"
.org 440,0
