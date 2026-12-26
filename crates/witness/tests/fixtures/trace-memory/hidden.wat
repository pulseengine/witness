;; `a && b && c` in $hidden, with c tested inside a try_table body, and `a || b || c` in $seen.
;; `again` calls $seen n times.
(module
 (func $hidden (export "hidden") (param $a i32) (param $b i32) (param $c i32) (result i32)
  (block $F (br_if $F (i32.eqz (local.get $a))) (br_if $F (i32.eqz (local.get $b))) (block $h (try_table (catch_all $h) (br_if $F (i32.eqz (local.get $c))))) (return (i32.const 1)))
  (i32.const 0))
 (func $seen (export "seen") (param $a i32) (param $b i32) (param $c i32) (result i32)
  (block $T (br_if $T (local.get $a)) (br_if $T (local.get $b)) (br_if $T (local.get $c)) (return (i32.const 0)))
  (i32.const 1))
 (func (export "again") (param $n i32) (result i32)
  (loop $L
   (drop (call $seen (i32.const 1) (i32.const 0) (i32.const 0)))
   (br_if $L (local.tee $n (i32.sub (local.get $n) (i32.const 1)))))
  (i32.const 0)))
