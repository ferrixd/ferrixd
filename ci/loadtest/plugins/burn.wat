;; Worst-case benchmark plugin: spins until its fuel budget runs out, on
;; every channel message. The call traps, the message is allowed (fail-open)
;; and the trap is logged — so each message costs one full `[plugins] fuel`
;; budget. Used by loadtest/run-benchmarks.py to measure what a budget costs.
(module
  (memory (export "memory") 1)
  (func (export "alloc") (param $size i32) (result i32) (i32.const 1024))
  (func (export "ferrix_on_message_v2") (param $ptr i32) (param $len i32) (result i32)
    (loop $spin (br $spin))
    (i32.const 0)))
