;; `(a && b) || c` in $f, whose i64 result has no trace record. The exported function returns `f(a, b, c) & d`.
(module
 (func $f (param $a i32) (param $b i32) (param $c i32) (result i64)
  (block $T (block $C (br_if $C (i32.eqz (local.get $a))) (br_if $T (local.get $b))) (br_if $T (local.get $c)) (return (i64.const 0)))
  (i64.const 1))
 (func (export "run") (param i32 i32 i32 i32) (result i32)
  (i32.and (i32.wrap_i64 (call $f (local.get 0) (local.get 1) (local.get 2))) (local.get 3))))
