/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

pub fn allocate(length: usize) -> *mut u8 {
    Box::into_raw(vec![0_u8; length].into_boxed_slice()).cast()
}

/// # Safety
///
/// Only one call can use `pointer`, which must be the result of `allocate` with the same `length`.
pub unsafe fn take_input(pointer: *mut u8, length: usize) -> Vec<u8> {
    let bytes = std::ptr::slice_from_raw_parts_mut(pointer, length);
    unsafe { Box::from_raw(bytes) }.into_vec()
}

pub fn address_and_length(output: Vec<u8>) -> u64 {
    let output = Box::leak(output.into_boxed_slice());
    (output.as_ptr().addr() as u64) << 32 | output.len() as u64
}
