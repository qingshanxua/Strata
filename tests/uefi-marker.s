# QEMU-only x64 EFI application. Exit the emulator with a recognizable
# debug string as soon as firmware transfers control. No disk access.
# as --64 -o marker.o tests/uefi-marker.s
# ld -mi386pep -e efi_main --subsystem 10 --enable-reloc-section -o marker.efi marker.o
.text
.globl efi_main
efi_main:
    cld
    movq pointer(%rip), %rsi
    movw $0xe9,%dx
1:  lodsb
    testb %al,%al
    jz 2f
    outb %al,%dx
    jmp 1b
2:  movw $0xf4,%dx
    movl $0x21,%eax
    outl %eax,%dx
3:  hlt
    jmp 3b
.data
pointer: .quad message
message: .asciz "STRATA-UEFI-OK"
