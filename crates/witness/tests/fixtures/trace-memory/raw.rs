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
#[inline(never)]
fn yes(result: u32) -> i32 {
    get(result) as i32
}
#[inline(never)]
fn no() -> i32 {
    get(7) as i32 - 7
}
/// The compiler branches on the integers themselves, not on 0 or 1.
#[unsafe(no_mangle)]
#[inline(never)]
pub extern "C" fn or2(x: u32, y: u32) -> i32 {
    if get(x) != 0 || get(y) != 0 {
        return yes(1);
    }
    no()
}
/// `result` is what the function returns when the decision is true.
#[unsafe(no_mangle)]
#[inline(never)]
pub extern "C" fn mixed3(x: u32, y: u32, z: u32, result: u32) -> i32 {
    if (get(x) != 0 && get(y) != 0) || get(z) != 0 {
        return yes(result);
    }
    no()
}
#[unsafe(no_mangle)]
#[inline(never)]
pub extern "C" fn mixed3b(x: u32, y: u32, z: u32, result: u32) -> i32 {
    if (get(x) != 0 || get(y) != 0) && get(z) != 0 {
        return yes(result);
    }
    no()
}
#[inline(never)]
fn get64(v: u64) -> u64 {
    u64::from(get(v as u32)) | u64::from(get((v >> 32) as u32)) << 32
}
#[unsafe(no_mangle)]
#[inline(never)]
pub extern "C" fn wide2(x: u64, y: u64) -> i32 {
    if get64(x) != 0 || get64(y) != 0 {
        return yes(1);
    }
    no()
}
