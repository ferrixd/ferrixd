;; A module of plugin ABI 6, with every host function and hook of that level.
;; FROZEN: it stands for the plugins built against this level. A change of the
;; host that needs a change here breaks them. tests/plugin_abi.rs has the rules.
;;
;; The first letter of a channel message picks the host function to call, in
;; the order of the imports (A is the first). A query returns its answer as the
;; reason for blocking; an action blocks when the server refuses it.
(module
  (import "ferrix" "log" (func $log (param i32 i32)))
  (import "ferrix" "set_text" (func $set_text (param i32 i32)))
  (import "ferrix" "set_reason" (func $set_reason (param i32 i32)))
  (import "ferrix" "kv_set" (func $kv_set (param i32 i32 i32 i32) (result i32)))
  (import "ferrix" "kv_get" (func $kv_get (param i32 i32 i32 i32) (result i32)))
  (import "ferrix" "now_ms" (func $now_ms (result i64)))
  (import "ferrix" "channel_members" (func $channel_members (param i32 i32 i32 i32) (result i32)))
  (import "ferrix" "user_info" (func $user_info (param i32 i32 i32 i32) (result i32)))
  (import "ferrix" "send_notice" (func $send_notice (param i32 i32 i32 i32) (result i32)))
  (import "ferrix" "log_at" (func $log_at (param i32 i32 i32)))
  (import "ferrix" "user_channels" (func $user_channels (param i32 i32 i32 i32) (result i32)))
  (import "ferrix" "channel_info" (func $channel_info (param i32 i32 i32 i32) (result i32)))
  (import "ferrix" "server_info" (func $server_info (param i32 i32) (result i32)))
  (import "ferrix" "config_get" (func $config_get (param i32 i32 i32 i32) (result i32)))
  (import "ferrix" "random_bytes" (func $random_bytes (param i32 i32) (result i32)))
  (import "ferrix" "send_message" (func $send_message (param i32 i32 i32 i32) (result i32)))
  (import "ferrix" "kick" (func $kick (param i32 i32 i32 i32 i32 i32) (result i32)))
  (import "ferrix" "set_mode" (func $set_mode (param i32 i32 i32 i32) (result i32)))
  (import "ferrix" "set_topic" (func $set_topic (param i32 i32 i32 i32) (result i32)))
  (import "ferrix" "kline" (func $kline (param i32 i32 i32 i32) (result i32)))
  (import "ferrix" "gline" (func $gline (param i32 i32 i32 i32) (result i32)))
  (import "ferrix" "connect" (func $connect (param i32 i32) (result i32)))
  (import "ferrix" "squit" (func $squit (param i32 i32 i32 i32) (result i32)))
  (import "ferrix" "http_request" (func $http_request (param i32 i32) (result i32)))
  (import "ferrix" "bot_join" (func $bot_join (param i32 i32) (result i32)))
  (import "ferrix" "bot_part" (func $bot_part (param i32 i32 i32 i32) (result i32)))
  (import "ferrix" "bot_say" (func $bot_say (param i32 i32) (result i32)))
  (import "ferrix" "bot_commands" (func $bot_commands (param i32 i32) (result i32)))
  (import "ferrix" "bot_workflow" (func $bot_workflow (param i32 i32) (result i32)))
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
  (data (i32.const 832) "{\"commands\":[{\"name\":\"hi\",\"description\":\"Say hi\",\"contexts\":[\"pm\"]}]}")
  (data (i32.const 960) "{\"workflow\":\"w\",\"state\":\"start\",\"target\":\"#c\"}")
  (data (i32.const 704) "greeting")
  (data (i32.const 768) "last")
  (func (export "alloc") (param i32) (result i32) (i32.const 65536))
  (func (export "ferrix_on_message") (param $ptr i32) (param $len i32) (result i32)
    (local $n i32)
    (local $op i32)
    (local.set $op (i32.sub (i32.load8_u (local.get $ptr)) (i32.const 65)))
    (if (i32.eq (local.get $op) (i32.const 0)) (then ;; A: log
      (call $log (local.get $ptr) (local.get $len)) (return (i32.const 0))))
    (if (i32.eq (local.get $op) (i32.const 1)) (then ;; B: set_text
      (call $set_text (local.get $ptr) (local.get $len)) (return (i32.const 0))))
    (if (i32.eq (local.get $op) (i32.const 2)) (then ;; C: set_reason
      (call $set_reason (local.get $ptr) (local.get $len)) (return (i32.const 1))))
    (if (i32.eq (local.get $op) (i32.const 3)) (then ;; D: kv_set
      (return (call $kv_set (i32.const 256) (i32.const 1) (i32.const 320) (i32.const 1)))))
    (if (i32.eq (local.get $op) (i32.const 4)) (then ;; E: kv_get
      (local.set $n (call $kv_get (i32.const 768) (i32.const 4) (i32.const 8192) (i32.const 1024)))
      (if (i32.lt_s (local.get $n) (i32.const 0)) (then (return (i32.const 0))))
      (call $set_reason (i32.const 8192) (local.get $n)) (return (i32.const 1))))
    (if (i32.eq (local.get $op) (i32.const 5)) (then ;; F: now_ms
      (return (i64.eqz (call $now_ms)))))
    (if (i32.eq (local.get $op) (i32.const 6)) (then ;; G: channel_members
      (local.set $n (call $channel_members (i32.const 0) (i32.const 8) (i32.const 8192) (i32.const 1024)))
      (if (i32.lt_s (local.get $n) (i32.const 0)) (then (return (i32.const 0))))
      (call $set_reason (i32.const 8192) (local.get $n)) (return (i32.const 1))))
    (if (i32.eq (local.get $op) (i32.const 7)) (then ;; H: user_info
      (local.set $n (call $user_info (i32.const 64) (i32.const 5) (i32.const 8192) (i32.const 1024)))
      (if (i32.lt_s (local.get $n) (i32.const 0)) (then (return (i32.const 0))))
      (call $set_reason (i32.const 8192) (local.get $n)) (return (i32.const 1))))
    (if (i32.eq (local.get $op) (i32.const 8)) (then ;; I: send_notice
      (return (call $send_notice (i32.const 64) (i32.const 5) (i32.const 128) (i32.const 5)))))
    (if (i32.eq (local.get $op) (i32.const 9)) (then ;; J: log_at
      (call $log_at (i32.const 2) (local.get $ptr) (local.get $len)) (return (i32.const 0))))
    (if (i32.eq (local.get $op) (i32.const 10)) (then ;; K: user_channels
      (local.set $n (call $user_channels (i32.const 64) (i32.const 5) (i32.const 8192) (i32.const 1024)))
      (if (i32.lt_s (local.get $n) (i32.const 0)) (then (return (i32.const 0))))
      (call $set_reason (i32.const 8192) (local.get $n)) (return (i32.const 1))))
    (if (i32.eq (local.get $op) (i32.const 11)) (then ;; L: channel_info
      (local.set $n (call $channel_info (i32.const 0) (i32.const 8) (i32.const 8192) (i32.const 1024)))
      (if (i32.lt_s (local.get $n) (i32.const 0)) (then (return (i32.const 0))))
      (call $set_reason (i32.const 8192) (local.get $n)) (return (i32.const 1))))
    (if (i32.eq (local.get $op) (i32.const 12)) (then ;; M: server_info
      (local.set $n (call $server_info (i32.const 8192) (i32.const 1024)))
      (if (i32.lt_s (local.get $n) (i32.const 0)) (then (return (i32.const 0))))
      (call $set_reason (i32.const 8192) (local.get $n)) (return (i32.const 1))))
    (if (i32.eq (local.get $op) (i32.const 13)) (then ;; N: config_get
      (local.set $n (call $config_get (i32.const 704) (i32.const 8) (i32.const 8192) (i32.const 1024)))
      (if (i32.lt_s (local.get $n) (i32.const 0)) (then (return (i32.const 0))))
      (call $set_reason (i32.const 8192) (local.get $n)) (return (i32.const 1))))
    (if (i32.eq (local.get $op) (i32.const 14)) (then ;; O: random_bytes
      (return (i32.ne (call $random_bytes (i32.const 8192) (i32.const 16)) (i32.const 16)))))
    (if (i32.eq (local.get $op) (i32.const 15)) (then ;; P: send_message
      (return (call $send_message (i32.const 0) (i32.const 8) (i32.const 128) (i32.const 5)))))
    (if (i32.eq (local.get $op) (i32.const 16)) (then ;; Q: kick
      (return (call $kick (i32.const 0) (i32.const 8) (i32.const 64) (i32.const 5) (i32.const 192) (i32.const 7)))))
    (if (i32.eq (local.get $op) (i32.const 17)) (then ;; R: set_mode
      (return (call $set_mode (i32.const 0) (i32.const 8) (i32.const 384) (i32.const 10)))))
    (if (i32.eq (local.get $op) (i32.const 18)) (then ;; S: set_topic
      (return (call $set_topic (i32.const 0) (i32.const 8) (i32.const 128) (i32.const 5)))))
    (if (i32.eq (local.get $op) (i32.const 19)) (then ;; T: kline
      (return (call $kline (i32.const 448) (i32.const 15) (i32.const 192) (i32.const 7)))))
    (if (i32.eq (local.get $op) (i32.const 20)) (then ;; U: gline
      (return (call $gline (i32.const 448) (i32.const 15) (i32.const 192) (i32.const 7)))))
    (if (i32.eq (local.get $op) (i32.const 21)) (then ;; V: connect
      (return (call $connect (i32.const 512) (i32.const 12)))))
    (if (i32.eq (local.get $op) (i32.const 22)) (then ;; W: squit
      (return (call $squit (i32.const 512) (i32.const 12) (i32.const 192) (i32.const 7)))))
    (if (i32.eq (local.get $op) (i32.const 23)) (then ;; X: http_request
      (return (i32.le_s (call $http_request (i32.const 576) (i32.const 31)) (i32.const 0)))))
    (if (i32.eq (local.get $op) (i32.const 24)) (then ;; Y: bot_join
      (return (call $bot_join (i32.const 0) (i32.const 8)))))
    (if (i32.eq (local.get $op) (i32.const 25)) (then ;; Z: bot_part
      (return (call $bot_part (i32.const 0) (i32.const 8) (i32.const 192) (i32.const 7)))))
    (if (i32.eq (local.get $op) (i32.const 26)) (then ;; [: bot_say
      (return (call $bot_say (i32.const 640) (i32.const 49)))))
    (if (i32.eq (local.get $op) (i32.const 27)) (then ;; \: bot_commands
      (return (call $bot_commands (i32.const 832) (i32.const 69)))))
    (if (i32.eq (local.get $op) (i32.const 28)) (then ;; ]: bot_workflow
      (return (call $bot_workflow (i32.const 960) (i32.const 46)))))
    (i32.const 0))
;; The other hooks keep what they were given in the store (kv_get reads it),
;; and all but the message hook say "block".
  (func (export "ferrix_on_join") (param $ptr i32) (param $len i32) (result i32)
    (drop (call $kv_set (i32.const 768) (i32.const 4) (local.get $ptr) (local.get $len)))
    (i32.const 1))
  (func (export "ferrix_on_nick") (param $ptr i32) (param $len i32) (result i32)
    (drop (call $kv_set (i32.const 768) (i32.const 4) (local.get $ptr) (local.get $len)))
    (i32.const 1))
  (func (export "ferrix_on_topic") (param $ptr i32) (param $len i32) (result i32)
    (drop (call $kv_set (i32.const 768) (i32.const 4) (local.get $ptr) (local.get $len)))
    (i32.const 1))
  (func (export "ferrix_on_part") (param $ptr i32) (param $len i32) (result i32)
    (drop (call $kv_set (i32.const 768) (i32.const 4) (local.get $ptr) (local.get $len)))
    (i32.const 1))
  (func (export "ferrix_on_kick") (param $ptr i32) (param $len i32) (result i32)
    (drop (call $kv_set (i32.const 768) (i32.const 4) (local.get $ptr) (local.get $len)))
    (i32.const 1))
  (func (export "ferrix_on_mode") (param $ptr i32) (param $len i32) (result i32)
    (drop (call $kv_set (i32.const 768) (i32.const 4) (local.get $ptr) (local.get $len)))
    (i32.const 1))
  (func (export "ferrix_on_invite") (param $ptr i32) (param $len i32) (result i32)
    (drop (call $kv_set (i32.const 768) (i32.const 4) (local.get $ptr) (local.get $len)))
    (i32.const 1))
  (func (export "ferrix_on_private_message") (param $ptr i32) (param $len i32) (result i32)
    (drop (call $kv_set (i32.const 768) (i32.const 4) (local.get $ptr) (local.get $len)))
    (i32.const 1))
  (func (export "ferrix_on_connect") (param $ptr i32) (param $len i32) (result i32)
    (drop (call $kv_set (i32.const 768) (i32.const 4) (local.get $ptr) (local.get $len)))
    (i32.const 1))
  (func (export "ferrix_on_quit") (param $ptr i32) (param $len i32) (result i32)
    (drop (call $kv_set (i32.const 768) (i32.const 4) (local.get $ptr) (local.get $len)))
    (i32.const 1))
  (func (export "ferrix_on_away") (param $ptr i32) (param $len i32) (result i32)
    (drop (call $kv_set (i32.const 768) (i32.const 4) (local.get $ptr) (local.get $len)))
    (i32.const 1))
  (func (export "ferrix_on_account") (param $ptr i32) (param $len i32) (result i32)
    (drop (call $kv_set (i32.const 768) (i32.const 4) (local.get $ptr) (local.get $len)))
    (i32.const 1))
  (func (export "ferrix_on_timer") (param $ptr i32) (param $len i32) (result i32)
    (drop (call $kv_set (i32.const 768) (i32.const 4) (local.get $ptr) (local.get $len)))
    (i32.const 1))
  (func (export "ferrix_on_load") (param $ptr i32) (param $len i32) (result i32)
    (drop (call $kv_set (i32.const 768) (i32.const 4) (local.get $ptr) (local.get $len)))
    (i32.const 1))
  (func (export "ferrix_on_http_response") (param $ptr i32) (param $len i32) (result i32)
    (drop (call $kv_set (i32.const 768) (i32.const 4) (local.get $ptr) (local.get $len)))
    (i32.const 1))
  (func (export "ferrix_on_bot_message") (param $ptr i32) (param $len i32) (result i32)
    (drop (call $kv_set (i32.const 768) (i32.const 4) (local.get $ptr) (local.get $len)))
    (i32.const 1))
  (func (export "ferrix_on_tagmsg") (param $ptr i32) (param $len i32) (result i32)
    (drop (call $kv_set (i32.const 768) (i32.const 4) (local.get $ptr) (local.get $len)))
    (i32.const 1))
  (func (export "ferrix_on_bot_status") (param $ptr i32) (param $len i32) (result i32)
    (drop (call $kv_set (i32.const 768) (i32.const 4) (local.get $ptr) (local.get $len)))
    (i32.const 1))
  (func (export "ferrix_on_bot_command") (param $ptr i32) (param $len i32) (result i32)
    (drop (call $kv_set (i32.const 768) (i32.const 4) (local.get $ptr) (local.get $len)))
    (i32.const 1))
  (func (export "ferrix_on_bot_action") (param $ptr i32) (param $len i32) (result i32)
    (drop (call $kv_set (i32.const 768) (i32.const 4) (local.get $ptr) (local.get $len)))
    (i32.const 1)))
