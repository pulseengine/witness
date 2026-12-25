//! `a && b && matches!(c, 1 | 4 | 7)`, returned in different types. `n` is a number beside it.
#![no_std]
#[panic_handler]
fn panic(_: &core::panic::PanicInfo) -> ! {
    loop {}
}
#[derive(PartialEq)]
#[repr(u8)]
pub enum Small {
    No = 0,
    Yes = 1,
}
pub struct One(bool);
pub struct Pair {
    n: u8,
    d: bool,
}
macro_rules! decision {
    ($a:ident, $b:ident, $c:ident) => {
        *$a < 0 && (*$b & 4) != 0 && matches!($c, 1 | 4 | 7)
    };
}
macro_rules! case {
    ($inner:ident, $name:ident, $t:ty, $d:ident, $n:ident, $make:expr, $r:ident, $read:expr) => {
        #[inline(never)]
        fn $inner(a: &i32, b: &u32, c: u32, $n: u8) -> $t {
            let $d = decision!(a, b, c);
            $make
        }
        /// 1 if the decision is true.
        #[unsafe(no_mangle)]
        pub extern "C" fn $name(a: i32, b: u32, c: u32, n: u32) -> u32 {
            let $r = $inner(&a, &b, c, n as u8);
            unsafe { core::ptr::write_volatile(&raw mut N, n) };
            ($read) as u32
        }
    };
}
static mut N: u32 = 0;
case!(f0, t_bool, bool, d, _n, d, r, r);
case!(f1, t_option, Option<bool>, d, _n, Some(d), r, r == Some(true));
case!(f2, t_result, Result<bool, ()>, d, _n, Ok(d), r, r == Ok(true));
case!(f3, t_small, Small, d, _n, if d { Small::Yes } else { Small::No }, r, r == Small::Yes);
case!(f4, t_one, One, d, _n, One(d), r, r.0);
case!(f5, t_tuple, (u8, bool), d, n, (n, d), r, r.1 && r.0 < 9);
case!(f6, t_pair, Pair, d, n, Pair { n, d }, r, r.d && r.n < 9);
case!(f7, t_array, [u8; 2], d, n, [n, d as u8], r, r[1] == 1 && r[0] < 9);
