/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use std::sync::{Mutex, PoisonError};
use std::time::Duration;

use anyhow::{Result, ensure};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::net::TcpStream;
use tokio::task::JoinSet;
use tracing::warn;

const IMPORT_REQUEST_CODE: [u8; 2] = 0x8003_u16.to_be_bytes();
const IMPORT_REQUEST_LENGTH: usize = 40;
const BUS_ID_OFFSET: usize = 8;
const FAILED_IMPORT_WAIT: Duration = Duration::from_secs(1);

pub(crate) async fn accept_guest_imports<Guest, Connecting>(
    connect_guest: impl Fn() -> Connecting,
    usbipd: &'static str,
    bound_bus_ids: &Mutex<Vec<String>>,
) -> Result<()>
where
    Guest: AsyncRead + AsyncWrite + Unpin + Send + 'static,
    Connecting: Future<Output = Result<Guest>>,
{
    let mut imports = JoinSet::new();
    loop {
        let mut guest = connect_guest().await?;
        let mut request = [0; IMPORT_REQUEST_LENGTH];
        let bus_id = async {
            guest.read_exact(&mut request).await?;
            let bus_id = parse_import_bus_id(&request)?;
            let bound = bound_bus_ids.lock().unwrap_or_else(PoisonError::into_inner);
            ensure!(
                bound.contains(&bus_id),
                "The guest asked for the USB device {bus_id}, which is not bound for this guest"
            );
            Ok(bus_id)
        };
        let bus_id = match bus_id.await {
            Ok(bus_id) => bus_id,
            Err(e) => {
                warn!(error = %e, "USB import by the guest failed");
                drop(guest);
                tokio::time::sleep(FAILED_IMPORT_WAIT).await;
                continue;
            }
        };
        while imports.try_join_next().is_some() {}
        imports.spawn(async move {
            let import = async {
                let mut usbipd = TcpStream::connect(usbipd).await?;
                usbipd.write_all(&request).await?;
                tokio::io::copy_bidirectional(&mut guest, &mut usbipd).await
            };
            if let Err(e) = import.await {
                warn!(%bus_id, error = %e, "USB import by the guest failed");
            }
        });
    }
}

fn parse_import_bus_id(request: &[u8; IMPORT_REQUEST_LENGTH]) -> Result<String> {
    ensure!(
        request[2..4] == IMPORT_REQUEST_CODE,
        "The first message from the guest is not an import request for USB/IP"
    );
    let bus_id = request[BUS_ID_OFFSET..]
        .split(|byte| *byte == 0)
        .next()
        .unwrap_or_default();
    Ok(std::str::from_utf8(bus_id)?.to_owned())
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use tokio::io::DuplexStream;
    use tokio::net::TcpListener;
    use tokio::sync::Mutex as AsyncMutex;
    use tokio::sync::mpsc;

    use super::*;

    fn request(code: u16, bus_id: &str) -> [u8; IMPORT_REQUEST_LENGTH] {
        let mut request = [0; IMPORT_REQUEST_LENGTH];
        request[..2].copy_from_slice(&0x0111_u16.to_be_bytes());
        request[2..4].copy_from_slice(&code.to_be_bytes());
        request[BUS_ID_OFFSET..BUS_ID_OFFSET + bus_id.len()].copy_from_slice(bus_id.as_bytes());
        request
    }

    #[test]
    fn only_an_import_request_names_a_bus_id() {
        assert_eq!(
            parse_import_bus_id(&request(0x8003, "1-2.4")).unwrap(),
            "1-2.4"
        );
        assert!(parse_import_bus_id(&request(0x8005, "")).is_err());
    }

    #[tokio::test]
    async fn a_guest_imports_two_bound_devices_at_once_and_no_other_device() {
        let usbipd = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address: &'static str = usbipd.local_addr().unwrap().to_string().leak();
        let (connections, waiting) = mpsc::unbounded_channel::<DuplexStream>();
        let waiting = Arc::new(AsyncMutex::new(waiting));
        let bound = Mutex::new(vec!["1-2".to_owned(), "1-3".to_owned()]);

        let mut attached = Vec::new();
        let guest_side = async {
            for bus_id in ["1-2", "9-9", "1-3"] {
                let (host, mut guest) = tokio::io::duplex(1024);
                connections.send(host).unwrap();
                guest.write_all(&request(0x8003, bus_id)).await.unwrap();
                if bus_id == "9-9" {
                    assert_eq!(guest.read(&mut [0; 1]).await.unwrap(), 0);
                    continue;
                }
                let (mut device, _) = usbipd.accept().await.unwrap();
                let mut received = [0; IMPORT_REQUEST_LENGTH];
                device.read_exact(&mut received).await.unwrap();
                assert_eq!(received, request(0x8003, bus_id));
                attached.push((guest, device));
            }
            for (guest, device) in &mut attached {
                device.write_all(b"urb").await.unwrap();
                let mut reply = [0; 3];
                guest.read_exact(&mut reply).await.unwrap();
                assert_eq!(&reply, b"urb");
            }
        };
        let connect = || {
            let waiting = Arc::clone(&waiting);
            async move { Ok(waiting.lock().await.recv().await.unwrap()) }
        };
        tokio::select! {
            ended = accept_guest_imports(connect, address, &bound) => panic!("{ended:?}"),
            () = guest_side => {}
        }
    }
}
