#![no_std]
#[panic_handler]
fn panic(_: &core::panic::PanicInfo) -> ! {
    loop {}
}
static mut S: u32 = 0;
/// A condition the compiler can't see through, so each one stays a branch.
#[inline(never)]
fn c(v: u32, i: u32) -> bool {
    unsafe {
        core::ptr::write_volatile(&raw mut S, v);
        core::ptr::read_volatile(&raw const S) >> i & 1 != 0
    }
}
#[inline(never)]
fn yes() -> i32 {
    unsafe { core::ptr::write_volatile(&raw mut S, 1) };
    1
}
#[inline(never)]
fn no() -> i32 {
    unsafe { core::ptr::write_volatile(&raw mut S, 7) };
    0
}
#[inline(never)]
fn decide(v: u32) -> i32 {
    if (c(v, 0) && c(v, 1)) || c(v, 2) {
        return yes();
    }
    no()
}
#[unsafe(no_mangle)]
pub extern "C" fn one(v: u32) -> i32 {
    decide(v)
}
#[unsafe(no_mangle)]
pub extern "C" fn many(l: u32, mut k: u32, m: u32, mut j: u32, f: u32) -> i32 {
    let mut n = 0;
    while k > 0 {
        n += decide(l);
        k -= 1;
    }
    while j > 0 {
        n += decide(m);
        j -= 1;
    }
    n + decide(f)
}
