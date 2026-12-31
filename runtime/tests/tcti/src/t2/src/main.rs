// Does a vector register keep its value while the program only does integer work?
use std::arch::asm;
use std::hash::{Hash, Hasher};
use std::time::Instant;

#[repr(C, align(16))]
struct Regs([u128; 32]);

/// Loads v0..v31 from `input`, spins `spin` times (optionally making a getpid system call each `sys` turns), stores them to `out`.
unsafe fn hold(input: &Regs, out: &mut Regs, spin: u64, syscalls: u64) {
    asm!(
        "ldp q0, q1, [x9, #0]", "ldp q2, q3, [x9, #32]", "ldp q4, q5, [x9, #64]", "ldp q6, q7, [x9, #96]",
        "ldp q8, q9, [x9, #128]", "ldp q10, q11, [x9, #160]", "ldp q12, q13, [x9, #192]", "ldp q14, q15, [x9, #224]",
        "ldp q16, q17, [x9, #256]", "ldp q18, q19, [x9, #288]", "ldp q20, q21, [x9, #320]", "ldp q22, q23, [x9, #352]",
        "ldp q24, q25, [x9, #384]", "ldp q26, q27, [x9, #416]", "ldp q28, q29, [x9, #448]", "ldp q30, q31, [x9, #480]",
        "2:",
        "cbz x12, 3f",
        "mov x8, #172", "svc 0", "sub x12, x12, #1",
        "3:",
        "mov x13, x11",
        "4:", "subs x13, x13, #1", "b.ne 4b",
        "cbnz x12, 2b",
        "stp q0, q1, [x10, #0]", "stp q2, q3, [x10, #32]", "stp q4, q5, [x10, #64]", "stp q6, q7, [x10, #96]",
        "stp q8, q9, [x10, #128]", "stp q10, q11, [x10, #160]", "stp q12, q13, [x10, #192]", "stp q14, q15, [x10, #224]",
        "stp q16, q17, [x10, #256]", "stp q18, q19, [x10, #288]", "stp q20, q21, [x10, #320]", "stp q22, q23, [x10, #352]",
        "stp q24, q25, [x10, #384]", "stp q26, q27, [x10, #416]", "stp q28, q29, [x10, #448]", "stp q30, q31, [x10, #480]",
        in("x9") input, in("x10") out, in("x11") spin, inout("x12") syscalls => _, out("x13") _, out("x8") _, out("x0") _,
        out("v0") _, out("v1") _, out("v2") _, out("v3") _, out("v4") _, out("v5") _, out("v6") _, out("v7") _,
        out("v8") _, out("v9") _, out("v10") _, out("v11") _, out("v12") _, out("v13") _, out("v14") _, out("v15") _,
        out("v16") _, out("v17") _, out("v18") _, out("v19") _, out("v20") _, out("v21") _, out("v22") _, out("v23") _,
        out("v24") _, out("v25") _, out("v26") _, out("v27") _, out("v28") _, out("v29") _, out("v30") _, out("v31") _,
    );
}
fn vreg_hold(name: &str, rounds: u64, spin: u64, syscalls: u64) {
    let mut input = Regs([0; 32]); let mut out = Regs([0; 32]);
    let mut bad = 0; let mut notes = Vec::new();
    let started = Instant::now();
    for round in 0..rounds {
        for i in 0..32u128 { input.0[i as usize] = (0x1111_1111_1111_1111_1111_1111_1111_1111u128 * (i % 15 + 1)) ^ ((round as u128) << 64) ^ (i << 120) ^ (round as u128 * 7 + i); }
        unsafe { hold(&input, &mut out, spin, syscalls); }
        let wrong: Vec<usize> = (0..32).filter(|i| input.0[*i] != out.0[*i]).collect();
        if !wrong.is_empty() {
            bad += 1;
            if notes.len() < 5 {
                let i = wrong[0];
                let from = (0..32).find(|j| input.0[*j] == out.0[i]).map(|j| format!(" (= input of v{j})")).unwrap_or_default();
                notes.push(format!("round {round}: {} regs wrong {:?}; v{i} got {:032x} want {:032x}{from}", wrong.len(), &wrong[..wrong.len().min(8)], out.0[i], input.0[i]));
            }
        }
    }
    println!("{name}: {bad}/{rounds} in {:.1}s\n  {}", started.elapsed().as_secs_f64(), notes.join("\n  "));
}
fn siphash(n: u64) {
    let mut sum = 0u64;
    for i in 0..n {
        let mut h = std::collections::hash_map::DefaultHasher::new();
        (i * 0x9E3779B97F4A7C15).hash(&mut h);
        sum = sum.rotate_left(5) ^ h.finish();
    }
    println!("siphash: {sum:016x}");
}
fn main() {
    let only: Vec<String> = std::env::args().skip(1).collect();
    let run = |name: &str| only.is_empty() || only.iter().any(|a| a == name);
    if run("siphash") { siphash(200000); siphash(200000); }
    if run("vreg_hold") { vreg_hold("vreg_hold", 1500, 200000, 0); }
    if run("vreg_short") { vreg_hold("vreg_short", 100000, 200, 0); }
    if run("vreg_syscall") { vreg_hold("vreg_syscall", 3000, 100, 200); }
    println!("T2-DONE");
}
