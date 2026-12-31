// Vector compares against zero, element by element, against plain integer arithmetic.
use std::arch::asm;
macro_rules! check {
    ($name:literal, $insn:literal, $ty:ty, $want:expr) => { check!($name, $insn, $ty, $want, 16) };
    ($name:literal, $insn:literal, $ty:ty, $want:expr, $bytes:expr) => {{
        let mut bad = 0; let mut total = 0; let mut note = String::new();
        let vals: Vec<$ty> = vec![0, 1, -1, 2, -2, 0x7f, -0x80, 5, 0, 0, 3, -3, 0, 100, -100, 0];
        let per = $bytes / std::mem::size_of::<$ty>();
        for chunk in vals.chunks(per) {
            let mut input = [0 as $ty; 16]; input[..per].copy_from_slice(chunk);
            let mut out = [0 as $ty; 16];
            unsafe { asm!("ldr q0, [{i}]", $insn, "str q0, [{o}]", i = in(reg) input.as_ptr(), o = in(reg) out.as_mut_ptr(), out("v0") _); }
            for k in 0..per {
                total += 1;
                let want: $ty = if $want(input[k]) { -1 } else { 0 };
                if out[k] != want { bad += 1; if note.is_empty() { note = format!("element {} gives {:#x}, should be {:#x}", input[k], out[k], want); } }
            }
        }
        println!("{}: {bad}/{total} wrong {note}", $name);
    }};
}
fn main() {
    check!("cmlt.16b #0", "cmlt v0.16b, v0.16b, #0", i8, |x| x < 0);
    check!("cmle.16b #0", "cmle v0.16b, v0.16b, #0", i8, |x| x <= 0);
    check!("cmgt.16b #0", "cmgt v0.16b, v0.16b, #0", i8, |x| x > 0);
    check!("cmge.16b #0", "cmge v0.16b, v0.16b, #0", i8, |x| x >= 0);
    check!("cmeq.16b #0", "cmeq v0.16b, v0.16b, #0", i8, |x| x == 0);
    check!("cmlt.8b #0", "cmlt v0.8b, v0.8b, #0", i8, |x| x < 0, 8);
    check!("cmle.8b #0", "cmle v0.8b, v0.8b, #0", i8, |x| x <= 0, 8);
    check!("cmlt.8h #0", "cmlt v0.8h, v0.8h, #0", i16, |x| x < 0);
    check!("cmlt.4s #0", "cmlt v0.4s, v0.4s, #0", i32, |x| x < 0);
    check!("cmlt.2d #0", "cmlt v0.2d, v0.2d, #0", i64, |x| x < 0);
    check!("cmle.2d #0", "cmle v0.2d, v0.2d, #0", i64, |x| x <= 0);
    check!("sshr.16b #7", "sshr v0.16b, v0.16b, #7", i8, |x| x < 0);
    check!("sshr.8b #7", "sshr v0.8b, v0.8b, #7", i8, |x| x < 0, 8);
    check!("sshr.2d #63", "sshr v0.2d, v0.2d, #63", i64, |x| x < 0);
    println!("T3-DONE");
}
