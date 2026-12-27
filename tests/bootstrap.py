"""Tiny in-memory BIOS harness. Requires Python and Unicorn 2.x. No drive I/O."""
from pathlib import Path
import struct
from unicorn import Uc, UC_ARCH_X86, UC_MODE_16, UC_HOOK_INTR
from unicorn.x86_const import (
    UC_X86_REG_CS, UC_X86_REG_EFLAGS, UC_X86_REG_AH, UC_X86_REG_AL,
    UC_X86_REG_BX, UC_X86_REG_CX, UC_X86_REG_DL, UC_X86_REG_DS,
    UC_X86_REG_ES, UC_X86_REG_SI,
)
code=(Path(__file__).resolve().parents[1]/'src/boot/active.bin').read_bytes()
assert len(code)==440

def case(index=0,cs=0,dl=128,failure=''):
    disk=bytearray(512)
    disk[:440]=code
    disk[440:446]=b'TESTID'
    disk[510:]=b'\x55\xaa'
    for i in range(4):
        start=446+16*i
        disk[start]=128 if (i==index and failure!='none') or failure=='two' else 0
        disk[start+4]=238 if failure=='gpt' else 7
        struct.pack_into('<II',disk,start+8,0 if failure=='zero' else (0x12000000+i*0x800),2048)
    vm=Uc(UC_ARCH_X86,UC_MODE_16)
    vm.mem_map(0,0x100000)
    vm.mem_write(0x7c00,bytes(disk))
    vm.reg_write(UC_X86_REG_DL,dl)
    vm.reg_write(UC_X86_REG_CS,cs)
    vm.reg_write(UC_X86_REG_DS,0x4321)
    vm.reg_write(UC_X86_REG_ES,0x5768)
    calls=[]
    out=[]
    def bios(u,no,data):
        get=u.reg_read
        put=u.reg_write
        if no==0x13:
            assert get(UC_X86_REG_DL)==dl
            fn=get(UC_X86_REG_AH)
            calls.append(fn)
            assert fn in (0x41,0x42)
            if (failure,fn) in [('edd',0x41),('io',0x42)]:
                put(UC_X86_REG_EFLAGS,get(UC_X86_REG_EFLAGS)|1)
                return
            put(UC_X86_REG_EFLAGS,get(UC_X86_REG_EFLAGS)&~1)
            if fn==0x41:
                assert get(UC_X86_REG_BX)==0x55aa
                put(UC_X86_REG_BX,0xaa55)
                put(UC_X86_REG_CX,1)
                put(UC_X86_REG_DL,0)
            else:
                assert get(UC_X86_REG_DS)==0
                dap=u.mem_read(get(UC_X86_REG_SI),16)
                assert struct.unpack('<HHHHQ',dap)==(16,1,0x7c00,0,0x12000000+index*0x800)
                # Stub VBR has exactly one observable operation.
                record=bytearray(512)
                record[:2]=b'\xcd\x60'
                if failure!='vbr': record[510:]=b'\x55\xaa'
                u.mem_write(0x7c00,bytes(record))
                u.ctl_remove_cache(0x7c00,0x7e00)
                put(UC_X86_REG_DL,0)
        elif no==0x10:
            assert get(UC_X86_REG_AH)==14
            out.append(chr(get(UC_X86_REG_AL)))
        else:
            assert no in (0x18,0x60)
            calls.append(no)
            if no==0x60:
                assert get(UC_X86_REG_CS)==0 and get(UC_X86_REG_DS)==0
                assert get(UC_X86_REG_DL)==dl and get(UC_X86_REG_SI)==0x7be+16*index
            u.emu_stop()
    vm.hook_add(UC_HOOK_INTR,bios)
    vm.emu_start(0x7c00,0x100000,count=3000)
    if not failure:
        assert calls==[0x41,0x42,0x60] and not out,calls
    else:
        assert calls[-1:]==[0x18] and ''.join(out).startswith('Strata: '),(calls,out)
        if failure in ('gpt','zero','none','two'):assert calls==[0x18]
    assert vm.mem_read(0x600+440,72)==disk[440:]

if __name__=='__main__':
    for cs in (0,0x7c0):
        for i in range(4):
            for dl in (0x80,0x82):case(i,cs,dl)
    for failure in ('edd','io','vbr','gpt','zero','none','two'):case(failure=failure)
    print("PASS: 16 BIOS handoffs + 7 expected stops. Only EDD queries and one-sector reads.")
