/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use std::fs::File;
use std::os::unix::fs::OpenOptionsExt;
use std::path::Path;

use anyhow::{Context, Result};
use rustix::fs::OFlags;
use rustix::termios::{OptionalActions, isatty, tcgetattr, tcsetattr};
use tokio::io::{AsyncRead, AsyncWrite};
use tokio::net::unix::pipe;

pub(crate) fn open_raw_device(path: &Path) -> Result<File> {
    let flags = OFlags::NONBLOCK | OFlags::NOCTTY;
    let device = File::options()
        .read(true)
        .write(true)
        .custom_flags(flags.bits().cast_signed())
        .open(path)
        .with_context(|| format!("open {}", path.display()))?;
    if isatty(&device) {
        tcgetattr(&device)
            .and_then(|mut terminal| {
                terminal.make_raw();
                tcsetattr(&device, OptionalActions::Now, &terminal)
            })
            .with_context(|| format!("use {} as a raw terminal", path.display()))?;
    }
    Ok(device)
}

pub(crate) async fn copy_between_guest_and_device_file(
    guest: impl AsyncRead + AsyncWrite,
    device: File,
) -> std::io::Result<()> {
    let mut from_device = pipe::Receiver::from_file_unchecked(device.try_clone()?)?;
    let mut to_device = pipe::Sender::from_file_unchecked(device)?;
    let (mut from_guest, mut to_guest) = tokio::io::split(guest);
    tokio::select! {
        copied = tokio::io::copy(&mut from_device, &mut to_guest) => copied,
        copied = tokio::io::copy(&mut from_guest, &mut to_device) => copied,
    }
    .map(drop)
}

#[cfg(test)]
mod tests {
    use rustix::io::ioctl_fionbio;
    use rustix::pty::{OpenptFlags, grantpt, openpt, ptsname, unlockpt};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    use super::*;

    #[tokio::test]
    async fn a_silent_terminal_device_gets_the_bytes_of_the_guest_and_keeps_them_unchanged() {
        let far_end = openpt(OpenptFlags::RDWR | OpenptFlags::NOCTTY).unwrap();
        ioctl_fionbio(&far_end, true).unwrap();
        grantpt(&far_end).unwrap();
        unlockpt(&far_end).unwrap();
        let path = ptsname(&far_end, Vec::new()).unwrap();
        let device = open_raw_device(Path::new(path.to_str().unwrap())).unwrap();
        let far_end = File::from(far_end);
        let mut from_guest =
            pipe::Receiver::from_file_unchecked(far_end.try_clone().unwrap()).unwrap();
        let mut to_guest = pipe::Sender::from_file_unchecked(far_end).unwrap();
        let (host, mut guest) = tokio::io::duplex(1024);

        let conversation = async {
            guest.write_all(b"AT\n").await.unwrap();
            let mut command = [0; 3];
            from_guest.read_exact(&mut command).await.unwrap();
            assert_eq!(&command, b"AT\n");
            to_guest.write_all(b"\x03OK\r\n").await.unwrap();
            let mut answer = [0; 5];
            guest.read_exact(&mut answer).await.unwrap();
            assert_eq!(&answer, b"\x03OK\r\n");
        };
        tokio::select! {
            ended = copy_between_guest_and_device_file(host, device) => panic!("{ended:?}"),
            () = conversation => {}
        }
    }
}
