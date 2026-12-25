#![no_std]
#[panic_handler]
fn panic(_: &core::panic::PanicInfo) -> ! {
    loop {}
}
static mut S: u32 = 0;
/// Bit `i` of `v`. Bit `i + 8` ends the program there.
#[inline(never)]
fn c(v: u32, i: u32) -> bool {
    unsafe {
        core::ptr::write_volatile(&raw mut S, v);
        if core::ptr::read_volatile(&raw const S) >> (i + 8) & 1 != 0 {
            core::arch::wasm32::unreachable()
        }
        core::ptr::read_volatile(&raw const S) >> i & 1 != 0
    }
}
#[inline(never)]
fn set(v: u32) -> i32 {
    unsafe {
        core::ptr::write_volatile(&raw mut S, v);
        core::ptr::read_volatile(&raw const S) as i32
    }
}
/// Bit 4 calls `rec` again with nothing set, bit 5 ends the program after that.
#[inline(never)]
fn again(v: u32) {
    if c(v, 4) {
        rec(0);
        if v >> 5 & 1 != 0 {
            core::arch::wasm32::unreachable()
        }
    }
}
#[unsafe(no_mangle)]
#[inline(never)]
pub extern "C" fn rec(v: u32) -> i32 {
    if (c(v, 0) && c(v, 1)) || c(v, 2) {
        again(v);
        return set(1);
    }
    again(v);
    set(7) - 7
}
#[unsafe(no_mangle)]
#[inline(never)]
pub extern "C" fn wide(v: u32) -> i64 {
    if (c(v, 0) && c(v, 1)) || c(v, 2) {
        return set(1) as i64;
    }
    (set(7) - 7) as i64
}
