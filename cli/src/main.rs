/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

mod commands;
mod config;
mod download_file_path_and_write;
mod error;
mod input;
mod logfmt;
mod narinfo;
mod netrc;
pub mod output;
mod session_token_renewal;
mod signature_check;
mod tui;

use commands::base;

/// Terminate a command like `gradient account list | head -1` without a message. Keep SIGPIPE
/// ignored. Writes to a closed network connection need to return an error.
#[cfg(unix)]
fn exit_on_broken_pipe() {
    let show_panic = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |panic| {
        let is_output_closed = panic.payload_as_str().is_some_and(|message| {
            message.starts_with("failed printing to std") && message.contains("Broken pipe")
        });
        if is_output_closed {
            unsafe {
                libc::signal(libc::SIGPIPE, libc::SIG_DFL);
                libc::raise(libc::SIGPIPE);
            }
        }
        show_panic(panic);
    }));
}

fn main() -> std::io::Result<()> {
    #[cfg(unix)]
    exit_on_broken_pipe();
    base::run()
}

#[cfg(all(test, unix))]
mod tests {
    use std::io::{ErrorKind, IoSlice, Write as _};
    use std::os::unix::net::UnixStream;

    #[test]
    fn a_write_to_a_closed_connection_returns_an_error_instead_of_ending_the_program() {
        super::exit_on_broken_pipe();
        let (mut connection, other_end) = UnixStream::pair().expect("a connection");
        drop(other_end);

        let written = connection.write_vectored(&[IoSlice::new(b"upload")]);

        let error = written.expect_err("the other end is closed");
        assert_eq!(error.kind(), ErrorKind::BrokenPipe);
    }
}
