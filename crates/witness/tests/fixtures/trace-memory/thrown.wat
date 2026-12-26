;; `(a && b) || c` in $f. $check throws for c = 2; the exported function catches that and returns 0.
(module
 (tag $e)
 (func $check (param i32) (result i32) (if (i32.eq (local.get 0) (i32.const 2)) (then (throw $e))) (local.get 0))
 (func $f (param $a i32) (param $b i32) (param $c i32) (result i32)
  (block $T (block $C (br_if $C (i32.eqz (local.get $a))) (br_if $T (local.get $b))) (br_if $T (call $check (local.get $c))) (return (i32.const 0)))
  (i32.const 1))
 (func (export "run") (param i32 i32 i32) (result i32)
  (block $h (try_table (catch_all $h) (return (call $f (local.get 0) (local.get 1) (local.get 2)))))
  (i32.const 0)))
