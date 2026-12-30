;; SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
;; SPDX-License-Identifier: AGPL-3.0-only
(module
  (import "wasi_snapshot_preview1" "fd_write" (func (param i32 i32 i32 i32) (result i32)))
  (memory (export "memory") 1)
  (func (export "alloc") (param i32) (result i32) (i32.const 0))
  (func (export "parse") (param i32 i32 i32 i32) (result i64) (i64.const 0)))
