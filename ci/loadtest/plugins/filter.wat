;; A benchmark plugin: the work a simple content filter does on every
;; channel message. It receives the v2 JSON event, scans every byte of it
;; for a banned word ("spamword") and allows the message (0) when it is
;; absent. Its allocator hands out the same buffer for every call, so a long
;; run never grows its memory.
;;
;; Build it with `loadtest wat ci/loadtest/plugins/filter.wat filter.wasm`.
(module
  (memory (export "memory") 2)
  (func (export "alloc") (param $size i32) (result i32)
    (i32.const 1024))
  (func (export "ferrix_on_message_v2") (param $ptr i32) (param $len i32) (result i32)
    (local $i i32)
    (local $end i32)
    (local.set $i (local.get $ptr))
    (local.set $end (i32.sub (i32.add (local.get $ptr) (local.get $len)) (i32.const 8)))
    (block $done
      (loop $scan
        (br_if $done (i32.gt_s (local.get $i) (local.get $end)))
        ;; "spamword" as one little-endian 64-bit load.
        (if (i64.eq (i64.load (local.get $i)) (i64.const 0x64726f776d617073))
          (then (return (i32.const 1))))
        (local.set $i (i32.add (local.get $i) (i32.const 1)))
        (br $scan)))
    (i32.const 0)))
