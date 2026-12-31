"""rgprobe-trace.py <program> <args...>: runs the program under ptrace; when a thread gets SIGSEGV/SIGBUS/SIGILL,
prints its registers, the fault address and the memory around the hashbrown table being walked, then lets it die."""
import ctypes, os, signal, struct, sys
libc = ctypes.CDLL(None, use_errno=True)
libc.ptrace.restype = ctypes.c_long
libc.ptrace.argtypes = [ctypes.c_long, ctypes.c_long, ctypes.c_void_p, ctypes.c_void_p]
TRACEME, CONT, SETOPTIONS, GETSIGINFO, GETREGSET = 0, 7, 0x4200, 0x4202, 0x4204
class IOVec(ctypes.Structure):
    _fields_ = [("base", ctypes.c_void_p), ("len", ctypes.c_size_t)]
def regset(tid, kind, size):
    buf = ctypes.create_string_buffer(size)
    iov = IOVec(ctypes.cast(buf, ctypes.c_void_p), size)
    if libc.ptrace(GETREGSET, tid, kind, ctypes.byref(iov)) < 0: return None
    return buf.raw[:iov.len]
def mem(pid, addr, size):
    try:
        with open(f"/proc/{pid}/mem", "rb", 0) as f:
            f.seek(addr); return f.read(size)
    except Exception as e:
        return None
def hexdump(pid, label, addr, size):
    data = mem(pid, addr, size)
    print(f"  {label} @{addr:#x}: " + ("unreadable" if data is None else " ".join(data[i:i+8].hex() for i in range(0, len(data), 8))))
    return data
SEED = os.environ.get("RGPROBE_SEED")  # fixed getrandom() bytes and no address randomisation
QUIET = os.environ.get("RGPROBE_QUIET")
RESUME = 24 if SEED else CONT  # PTRACE_SYSCALL
pending = {}
randoms = 0
pid = os.fork()
if pid == 0:
    if SEED: libc.personality(0x0040000)
    libc.ptrace(TRACEME, 0, None, None)
    os.execv(sys.argv[1], sys.argv[1:])
_, status = os.waitpid(pid, 0)
libc.ptrace(SETOPTIONS, pid, None, 0x1 | 0x2 | 0x4 | 0x8)  # sysgood, fork, vfork, clone
libc.ptrace(RESUME, pid, None, None)
code = None
while True:
    try: tid, status = os.waitpid(-1, 0x40000000)
    except ChildProcessError: break
    if os.WIFEXITED(status) or os.WIFSIGNALED(status):
        if tid == pid:
            code = 128 + os.WTERMSIG(status) if os.WIFSIGNALED(status) else os.WEXITSTATUS(status)
        continue
    sig = os.WSTOPSIG(status); event = status >> 16
    if sig == (signal.SIGTRAP | 0x80):
        r = struct.unpack("34Q", regset(tid, 1, 272))
        if tid in pending:
            buf, size = pending.pop(tid)
            if buf is not None and r[0] == size:
                fill = (bytes.fromhex(SEED) * (size // len(bytes.fromhex(SEED)) + 1))[:size]
                with open(f"/proc/{pid}/mem", "r+b", 0) as f:
                    f.seek(buf); f.write(fill)
                randoms += 1
        else:
            pending[tid] = (r[0], r[1]) if r[8] == 278 else (None, 0)
        libc.ptrace(RESUME, tid, None, None); continue
    if event or sig in (signal.SIGTRAP, signal.SIGSTOP):
        libc.ptrace(RESUME, tid, None, None); continue
    if sig in (signal.SIGSEGV, signal.SIGBUS, signal.SIGILL):
        info = ctypes.create_string_buffer(128)
        libc.ptrace(GETSIGINFO, tid, None, info)
        signo, errno_, sicode = struct.unpack_from("iii", info.raw); addr = struct.unpack_from("Q", info.raw, 16)[0]
        r = struct.unpack("34Q", regset(tid, 1, 272)); x, sp, pc, pstate = r[:31], r[31], r[32], r[33]
        print(f"TRACE sig={signo} code={sicode} fault={addr:#x} pc={pc:#x} sp={sp:#x} pstate={pstate:#x} tid={tid} main={pid}")
        print("  x: " + " ".join(f"{i}={v:#x}" for i, v in enumerate(x)))
        fp = regset(tid, 2, 528)
        if fp: print("  v0=" + fp[:16].hex() + " v1=" + fp[16:32].hex())
        hexdump(pid, "code", pc - 0x58, 0x70)
        if pc == 0x4fe378:
            frame = hexdump(pid, "frame sp+0x130", sp + 0x130, 0x20)
            if frame:
                ctrl, mask, growth, items = struct.unpack("4Q", frame)
                print(f"  table ctrl={ctrl:#x} mask={mask:#x} growth_left={growth} items={items}; walk x22={x[22]:#x} x21={x[21]:#x} x20={x[20]} x24={x[24]:#x} x8={x[8]:#x} x9={x[9]:#x}")
                if mask < 4096:
                    c = mem(pid, ctrl, mask + 1 + 8)
                    if c:
                        print("  ctrl bytes: " + c.hex())
                        print(f"  full in ctrl: {sum(1 for b in c[:mask+1] if b < 0x80)}")
                    b = mem(pid, ctrl - (mask + 1) * 24, (mask + 1) * 24)
                    if b:
                        for i in range(mask + 1):
                            e = b[len(b) - (i + 1) * 24: len(b) - i * 24]
                            p, l, v = struct.unpack("3Q", e)
                            head = mem(pid, p, 16 + min(l, 24)) if c and c[i] < 0x80 else None
                            print(f"   [{i}] ctrl={c[i]:#04x} ptr={p:#x} len={l} val={v:#x}" + (f" arc={head[:16].hex()} str={head[16:]!r}" if head else ""))
        if not QUIET:
          try: print("  maps: " + " | ".join(l.strip() for l in open(f"/proc/{pid}/maps").read().splitlines()[:12]))
          except Exception as e: print("  maps unreadable", e)
    libc.ptrace(RESUME, tid, None, sig)
print("TRACE exit", code, "randoms", randoms)
sys.exit(code or 0)
