//! A plain `||` of comparisons. The compiler turns the last comparison round.
#![no_std]
#[panic_handler]
fn panic(_: &core::panic::PanicInfo) -> ! {
    loop {}
}
static mut S: u32 = 0;
/// Hides a value from the compiler.
#[inline(never)]
fn get(v: u32) -> u32 {
    unsafe {
        core::ptr::write_volatile(&raw mut S, v);
        core::ptr::read_volatile(&raw const S)
    }
}
#[unsafe(no_mangle)]
pub extern "C" fn or2(a: u32, b: u32) {
    if get(a) > 5 || get(b) > 5 {
        get(3);
    }
}
