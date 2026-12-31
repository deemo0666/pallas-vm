#!/usr/bin/env python3
"""patch_cmlt.py <in> <out>: rewrites every `cmlt Vd.T, Vn.T, #0` in an AArch64 ELF's .text as `sshr Vd.T, Vn.T, #(esize-1)`.

Both give all ones for a negative element and zero otherwise; QEMU's TCTI backend (UTM SE 5.0.8) gets cmlt wrong for
elements equal to zero (it emits LE for LT), and Rust's hash maps use cmlt on their control bytes.
"""
import struct, sys
data = bytearray(open(sys.argv[1], "rb").read())
assert data[:4] == b"\x7fELF" and data[4] == 2
shoff, = struct.unpack_from("<Q", data, 0x28)
shentsize, shnum, shstrndx = struct.unpack_from("<HHH", data, 0x3A)
sections = [struct.unpack_from("<IIQQQQIIQQ", data, shoff + i * shentsize) for i in range(shnum)]
names = sections[shstrndx]
count = 0
for name, kind, flags, addr, offset, size, *_ in sections:
    if not flags & 4 or kind != 1: continue  # executable PROGBITS
    for at in range(offset, offset + size - 3, 4):
        word, = struct.unpack_from("<I", data, at)
        # CMLT (zero), vector: 0 Q 0 01110 size 10000 01010 10 Rn Rd
        if word & 0xBF3FFC00 != 0x0E20A800: continue
        q = word & 0x40000000; esize = 8 << ((word >> 22) & 3)
        # SSHR, vector: 0 Q 0 011110 immh:immb 00000 1 Rn Rd, shift = 2*esize - immh:immb
        struct.pack_into("<I", data, at, 0x0F000400 | q | ((esize + 1) << 16) | (word & 0x3FF))
        count += 1
open(sys.argv[2], "wb").write(data)
print(f"{count} cmlt #0 rewritten")
