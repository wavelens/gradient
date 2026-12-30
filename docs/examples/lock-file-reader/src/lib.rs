/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

//! This template and crate `gradient-lockfile-reader` come under the AGPL-3.0-only license. Programs
//! built with them follow the same terms.

use gradient_lockfile_reader::{
    LockFilePackage, LockFileReadResult, export_lock_file_reader, parse_lock_file_bytes,
};

fn parse_lock_file(_file_name: &str, bytes: &[u8]) -> Result<LockFileReadResult, String> {
    parse_lock_file_bytes(bytes, read_packages)
}

fn read_packages(text: &str) -> Result<LockFileReadResult, String> {
    let mut read = LockFileReadResult::default();
    for (number, line) in (1..).zip(text.lines()) {
        let mut columns = line.split_whitespace();
        match (columns.next(), columns.next()) {
            (Some(name), Some(version)) => read.packages.push(LockFilePackage {
                name: name.to_owned(),
                version: version.to_owned(),
                license: columns.next().map(str::to_owned),
                ..Default::default()
            }),
            (Some(_), None) => read.unread_lines.push(number),
            (None, _) => {}
        }
    }
    Ok(read)
}

export_lock_file_reader!(["custom.lock"], parse_lock_file);
