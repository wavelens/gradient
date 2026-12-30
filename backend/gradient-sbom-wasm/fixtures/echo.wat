;; SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
;; SPDX-License-Identifier: AGPL-3.0-only
(module
  (memory (export "memory") 1)
  (global $end (mut i32) (i32.const 1024))
  (func (export "alloc") (param $length i32) (result i32)
    (local $start i32)
    (local.set $start (global.get $end))
    (global.set $end (i32.add (global.get $end) (local.get $length)))
    (loop $grow
      (if (i32.gt_u (global.get $end) (i32.mul (memory.size) (i32.const 65536)))
        (then
          (drop (memory.grow (i32.const 16)))
          (br $grow))))
    (local.get $start))
  (func (export "parse")
    (param $name i32) (param $name_length i32) (param $file i32) (param $file_length i32)
    (result i64)
    (if (i32.eqz (local.get $file_length))
      (then
        (local.set $file (local.get $name))
        (local.set $file_length (local.get $name_length))))
    (i64.or
      (i64.shl (i64.extend_i32_u (local.get $file)) (i64.const 32))
      (i64.extend_i32_u (local.get $file_length)))))
