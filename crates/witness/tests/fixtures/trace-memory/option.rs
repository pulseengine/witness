//! `Option<bool>` is one byte. The compiler returns the whole word of a shifted table, and the
//! upper bits are left over: with c = 0 the function returns 0x10100, and that is `Some(false)`.
#![no_std]
#[panic_handler]
fn panic(_: &core::panic::PanicInfo) -> ! {
    loop {}
}

#[inline(never)]
fn all(a: &i32, b: &u32, c: u32) -> Option<bool> {
    Some(*a < 0 && (*b & 4) != 0 && matches!(c, 1 | 4 | 7))
}

/// 1 if the decision is true.
#[no_mangle]
pub fn call(a: i32, b: u32, c: u32) -> u32 {
    (all(&a, &b, c) == Some(true)) as u32
}
