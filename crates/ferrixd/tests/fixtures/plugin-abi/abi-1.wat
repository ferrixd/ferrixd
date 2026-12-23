;; A module of plugin ABI 1, with every host function and hook of that level.
;; FROZEN: it stands for the plugins built against this level. A change of the
;; host that needs a change here breaks them. tests/plugin_abi.rs has the rules.
;;
;; The first letter of a channel message picks the host function to call, in
;; the order of the imports (A is the first). A query returns its answer as the
;; reason for blocking; an action blocks when the server refuses it.
(module
  (import "ferrix" "log" (func $log (param i32 i32)))
  (memory (export "memory") 2)
  (data (i32.const 0) "#general")
  (data (i32.const 64) "alice")
  (data (i32.const 128) "hello")
  (data (i32.const 192) "because")
  (data (i32.const 256) "k")
  (data (i32.const 320) "v")
  (data (i32.const 384) "+b bad!*@*")
  (data (i32.const 448) "*!*@bad.example")
  (data (i32.const 512) "peer.example")
  (data (i32.const 576) "{\"url\":\"https://api.example/x\"}")
  (data (i32.const 640) "{\"target\":\"#general\",\"text\":\"hi\",\"reply_to\":\"m1\"}")
  (data (i32.const 704) "greeting")
  (data (i32.const 768) "last")
  (func (export "alloc") (param i32) (result i32) (i32.const 65536))
  (func (export "ferrix_on_message") (param $ptr i32) (param $len i32) (result i32)
    (local $n i32)
    (local $op i32)
    (local.set $op (i32.sub (i32.load8_u (local.get $ptr)) (i32.const 65)))
    (if (i32.eq (local.get $op) (i32.const 0)) (then ;; A: log
      (call $log (local.get $ptr) (local.get $len)) (return (i32.const 0))))
    (i32.const 0))
;; The other hooks only answer:
;; "block".
  (func (export "ferrix_on_join") (param $ptr i32) (param $len i32) (result i32)
    (i32.const 1))
  (func (export "ferrix_on_nick") (param $ptr i32) (param $len i32) (result i32)
    (i32.const 1))
  (func (export "ferrix_on_topic") (param $ptr i32) (param $len i32) (result i32)
    (i32.const 1)))
