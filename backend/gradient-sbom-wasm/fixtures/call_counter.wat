;; SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
;; SPDX-License-Identifier: AGPL-3.0-only
(module
  (memory (export "memory") 1)
  (global $calls (mut i32) (i32.const 0))
  (data (i32.const 0) "{\"packages\":[{\"name\":\"calls\",\"version\":\"00\"}]}")
  (func (export "alloc") (param i32) (result i32) (i32.const 1024))
  (func (export "parse") (param i32 i32 i32 i32) (result i64)
    (global.set $calls (i32.add (global.get $calls) (i32.const 1)))
    (i32.store8 (i32.const 40) (i32.add (i32.load8_u (i32.const 40)) (i32.const 1)))
    (i32.store8 (i32.const 41) (i32.add (i32.const 48) (global.get $calls)))
    (i64.const 46)))
