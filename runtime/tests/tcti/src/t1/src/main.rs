// Self-checking tests for the phone's QEMU interpreter. Each prints "name: bad/total" and details of the first failures.
use std::arch::asm;
use std::collections::HashMap;
use std::sync::Arc;

unsafe fn mmap(len: usize) -> *mut u8 {
    let mut x0: usize = 0;
    asm!("svc 0", inout("x0") x0, in("x1") len, in("x2") 3usize, in("x3") 0x22usize, in("x4") usize::MAX, in("x5") 0usize, in("x8") 222usize);
    assert!(x0 < usize::MAX - 4096, "mmap failed");
    x0 as *mut u8
}
unsafe fn munmap(p: *mut u8, len: usize) {
    asm!("svc 0", inout("x0") p as usize => _, in("x1") len, in("x8") 215usize);
}
struct Rng(u64);
impl Rng {
    fn next(&mut self) -> u64 { self.0 ^= self.0 << 13; self.0 ^= self.0 >> 7; self.0 ^= self.0 << 17; self.0 }
}
fn key(i: u32, round: u32) -> Arc<[u8]> {
    let mut v = vec![0u8; 9];
    v.extend_from_slice(&(i * 2654435761u32 ^ round).to_le_bytes()[..(1 + i as usize % 4)]);
    v.push(i as u8); v.push((i >> 8) as u8);
    Arc::from(v)
}
fn hm(name: &str, rounds: u32, n: u32, reserve: usize) {
    let mut bad = 0; let mut notes = Vec::new();
    for round in 0..rounds {
        let keys: Vec<Arc<[u8]>> = (0..n).map(|i| key(i, round)).collect();
        let mut m: HashMap<Arc<[u8]>, u32> = HashMap::with_capacity(reserve);
        for (i, k) in keys.iter().enumerate() { m.insert(k.clone(), i as u32); }
        let missing = keys.iter().enumerate().filter(|(i, k)| m.get(*k) != Some(&(*i as u32))).count();
        let mut seen = 0; let mut empty = 0;
        for (k, _) in m.iter() { seen += 1; if k.len() == 0 { empty += 1; } }
        if missing != 0 || m.len() != n as usize || seen != n as usize || empty != 0 {
            bad += 1;
            if notes.len() < 4 { notes.push(format!("round {round}: len {} iterated {seen} missing {missing}", m.len())); }
        }
        std::mem::forget(m); // a broken table would crash on drop
    }
    println!("{name}: {bad}/{rounds} {}", notes.join("; "));
}
fn hm_u64(rounds: u32, n: u64) {
    let mut bad = 0; let mut note = String::new();
    for round in 0..rounds {
        let mut m: HashMap<u64, u64> = HashMap::new();
        for i in 0..n { m.insert(i * 0x9E3779B97F4A7C15 ^ round as u64, i); }
        let missing = (0..n).filter(|i| m.get(&(i * 0x9E3779B97F4A7C15 ^ round as u64)) != Some(i)).count();
        if missing != 0 || m.len() != n as usize { bad += 1; if note.is_empty() { note = format!("round {round}: len {} missing {missing}", m.len()); } }
        std::mem::forget(m);
    }
    println!("hm_u64: {bad}/{rounds} {note}");
}
// Copies `n` 24-byte records. kind 0: ldr q + ldr x / str q + str x (what hashbrown's resize does); 1: scalar ldp/stp + ldr/str.
unsafe fn copy24(src: *const u8, dst: *mut u8, n: usize, kind: u32) {
    for i in 0..n {
        let s = src.add(i * 24); let d = dst.add(i * 24);
        if kind == 0 {
            asm!("ldr q0, [{s}]", "ldr {t}, [{s}, #16]", "str q0, [{d}]", "str {t}, [{d}, #16]", s = in(reg) s, d = in(reg) d, t = out(reg) _, out("v0") _);
        } else {
            asm!("ldp {a}, {b}, [{s}]", "ldr {t}, [{s}, #16]", "stp {a}, {b}, [{d}]", "str {t}, [{d}, #16]", s = in(reg) s, d = in(reg) d, t = out(reg) _, a = out(reg) _, b = out(reg) _);
        }
    }
}
fn copy_test(name: &str, rounds: u32, kind: u32, touch_dst: bool, fresh_src: bool) {
    const N: usize = 4096; const LEN: usize = N * 24;
    let mut rng = Rng(0x1234567 + kind as u64);
    let mut bad_rounds = 0; let mut bad_records = 0; let mut notes = Vec::new();
    for round in 0..rounds {
        unsafe {
            let src = mmap(LEN); let dst = mmap(LEN);
            let s = std::slice::from_raw_parts_mut(src as *mut u64, N * 3);
            if !fresh_src { for w in s.iter_mut() { *w = rng.next() | 1; } }
            if touch_dst { for p in 0..LEN / 4096 { *dst.add(p * 4096) = 1; } }
            copy24(src, dst, N, kind);
            let d = std::slice::from_raw_parts(dst as *const u64, N * 3);
            let mut first = None; let mut count = 0;
            for i in 0..N { if s[i * 3..i * 3 + 3] != d[i * 3..i * 3 + 3] { count += 1; if first.is_none() { first = Some(i); } } }
            if count != 0 {
                bad_rounds += 1; bad_records += count;
                let i = first.unwrap();
                if notes.len() < 4 { notes.push(format!("round {round}: {count} records differ, first {i} dst offset in page {:#x} src {:x?} dst {:x?}", (dst as usize + i * 24) & 0xfff, &s[i * 3..i * 3 + 3], &d[i * 3..i * 3 + 3])); }
            }
            munmap(src, LEN); munmap(dst, LEN);
        }
    }
    println!("{name}: {bad_rounds}/{rounds} rounds, {bad_records} records {}", notes.join("; "));
}
#[repr(C, align(16))]
struct Four([u64; 4]);
fn swap_test(rounds: u64) {
    let mut a = Four([1, 2, 3, 4]); let mut b = Box::new(Four([5, 6, 7, 8]));
    let mut bad = 0u64; let mut note = String::new();
    for i in 0..rounds {
        let x = i * 4 + 9;
        b.0 = [x, x + 1, x + 2, x + 3];
        let before = a.0;
        unsafe { asm!("ldp q0, q1, [{a}]", "ldp q2, q3, [{b}]", "stp q0, q1, [{b}]", "stp q2, q3, [{a}]", a = in(reg) &mut a, b = in(reg) &mut *b, out("v0") _, out("v1") _, out("v2") _, out("v3") _); }
        if a.0 != [x, x + 1, x + 2, x + 3] || b.0 != before { bad += 1; if note.is_empty() { note = format!("i {i}: a {:?} b {:?}", a.0, b.0); } }
    }
    println!("swap32: {bad}/{rounds} {note}");
}
fn group_walk(rounds: u32) {
    const N: usize = 4096 * 6;
    let mut rng = Rng(77); let mut bad = 0; let mut note = String::new();
    for round in 0..rounds {
        unsafe {
            let ctrl = mmap(N);
            let c = std::slice::from_raw_parts_mut(ctrl, N);
            for b in c.iter_mut() { let r = rng.next(); *b = if r & 1 == 0 { 0xff } else { (r >> 8) as u8 & 0x7f }; }
            let want: u64 = c.iter().enumerate().filter(|(_, b)| **b < 0x80).map(|(i, _)| i as u64 * 3 + 1).sum();
            let mut got = 0u64; let mut p = ctrl; let mut base = 0u64;
            while (p as usize) < ctrl as usize + N {
                let mut bits: u64;
                asm!("ldr d0, [{p}], #8", "cmge v0.8b, v0.8b, #0", "fmov {x}, d0", "and {x}, {x}, #0x8080808080808080", p = inout(reg) p, x = out(reg) bits, out("v0") _);
                while bits != 0 {
                    let idx: u64;
                    asm!("rbit {t}, {b}", "clz {t}, {t}", "lsr {t}, {t}, #3", b = in(reg) bits, t = out(reg) idx);
                    bits &= bits - 1;
                    got += (base + idx) * 3 + 1;
                }
                base += 8;
            }
            if got != want { bad += 1; if note.is_empty() { note = format!("round {round}: got {got} want {want}"); } }
            munmap(ctrl, N);
        }
    }
    println!("group_walk: {bad}/{rounds} {note}");
}
fn qload(rounds: u32) {
    const LEN: usize = 4096 * 8;
    let mut rng = Rng(99); let mut bad = 0u64; let mut total = 0u64; let mut note = String::new();
    for _ in 0..rounds {
        unsafe {
            let m = mmap(LEN);
            let s = std::slice::from_raw_parts_mut(m, LEN);
            for b in s[..LEN / 2].iter_mut() { *b = rng.next() as u8; } // second half stays untouched
            for _ in 0..2000 {
                let off = (rng.next() as usize) % (LEN - 16);
                let mut out = [0u8; 16];
                asm!("ldr q0, [{p}]", "str q0, [{o}]", p = in(reg) m.add(off), o = in(reg) out.as_mut_ptr(), out("v0") _);
                total += 1;
                if out[..] != s[off..off + 16] { bad += 1; if note.is_empty() { note = format!("off {off:#x} got {out:x?} want {:x?}", &s[off..off + 16]); } }
            }
            munmap(m, LEN);
        }
    }
    println!("qload: {bad}/{total} {note}");
}
fn main() {
    let only: Vec<String> = std::env::args().skip(1).collect();
    let run = |name: &str| only.is_empty() || only.iter().any(|a| a == name);
    if run("hm_grow") { hm("hm_grow", 60, 511, 0); }
    if run("hm_reserved") { hm("hm_reserved", 60, 511, 1024); }
    if run("hm_u64") { hm_u64(60, 511); }
    if run("copy24_q_fresh") { copy_test("copy24_q_fresh", 30, 0, false, false); }
    if run("copy24_q_touched") { copy_test("copy24_q_touched", 30, 0, true, false); }
    if run("copy24_x_fresh") { copy_test("copy24_x_fresh", 30, 1, false, false); }
    if run("copy24_q_zero_src") { copy_test("copy24_q_zero_src", 30, 0, false, true); }
    if run("swap32") { swap_test(300000); }
    if run("group_walk") { group_walk(30); }
    if run("qload") { qload(30); }
    println!("T1-DONE");
}
