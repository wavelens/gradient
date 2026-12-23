/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use std::collections::{BTreeMap, BTreeSet};
use std::os::unix::fs::PermissionsExt;
use std::path::{Component, Path, PathBuf};
use std::time::Duration;

use anyhow::{Context, Result, anyhow, bail};
use gradient_wire::guest::{
    AGENT_RELAY_PORT_BASE, FIRST_PREPARE_VFIO_VERSION, GuestConnection, GuestNetwork, GuestRelay,
    GuestRelayKind, SupervisorReply, SupervisorRequest,
};
use gradient_wire::types::GuestSize;
use serde::Serialize;
use tokio::net::UnixStream;
use tokio_util::sync::CancellationToken;
use tracing::{debug, info, warn};

use crate::agent::{GUEST_BOOT_TIMEOUT, GuestBootError, wait_ready};
use crate::config::{MountConfig, VmConfig};
use crate::console::{CONSOLE_LOG, console_tail};
use crate::devices::DeviceUnit;
use crate::guest_dir::{
    API_SOCKET, SOCKET_DIR, connect_unix_socket_no_symlink, give_hypervisor_group_access,
};
use crate::hypervisor::{GuestImage, HypervisorApi, vm_config};
use crate::state::{GuestId, GuestState, HeldDevice, StoredRelay, write_state};
use crate::supervisor::{
    CONTROL_SOCKET, GuestSupervisorHostConfigurationError, TAP_PREFIX,
    guest_supervisor_directory_path,
};
use crate::unit::{GuestUnits, unit_name};
use crate::vsock::VSOCK_SOCKET;
use crate::writable_store::create_writable_store;

pub const WORK_MOUNT_TAG: &str = "work";
const SOCKET_WAIT: Duration = Duration::from_secs(30);
const USBIP_PORT: u16 = 3240;

pub struct PlugPlan {
    pub units: Vec<(String, DeviceUnit)>,
    pub mounts: Vec<(MountConfig, PathBuf)>,
    pub work_disk_image_path: PathBuf,
    pub network: Option<GuestNetwork>,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct PluggedDevices {
    pub guest_devices: BTreeMap<String, Vec<String>>,
    pub relays: Vec<GuestRelay>,
    pub usb_bus_ids: Vec<String>,
    pub groups: Vec<String>,
}

pub struct Guest {
    state: GuestState,
    guests_dir: PathBuf,
    dir: PathBuf,
    api: HypervisorApi,
    control: Option<GuestConnection<UnixStream>>,
    bridge: String,
    mounts: Vec<MountConfig>,
}

impl Guest {
    pub fn from_state(config: &VmConfig, state: GuestState) -> Guest {
        let dir = config.guests_dir.join(state.guest_id.to_string());
        Guest {
            api: HypervisorApi::new(state.api_socket.clone()),
            state,
            guests_dir: config.guests_dir.clone(),
            dir,
            control: None,
            bridge: config.bridge.clone(),
            mounts: config.mounts.clone(),
        }
    }

    pub async fn boot(
        units: &GuestUnits,
        config: &VmConfig,
        image: &GuestImage,
        cid: u32,
        stop: &CancellationToken,
    ) -> Result<Guest, GuestBootError> {
        let guest_id = GuestId::new();
        let dir = config.guests_dir.join(guest_id.to_string());
        std::fs::create_dir_all(&config.guests_dir)
            .and_then(|()| std::fs::create_dir(&dir))
            .map_err(|e| GuestBootError(format!("create {}: {e}", dir.display())))?;
        let state = GuestState {
            unit: unit_name(&guest_id),
            guest_id,
            cid,
            api_socket: dir.join(SOCKET_DIR).join(API_SOCKET),
            address: None,
            tap: None,
            job: None,
            devices_held: Vec::new(),
            mounts: Vec::new(),
            relays: Vec::new(),
            usb_bus_ids: Vec::new(),
            per_job_dirs: Vec::new(),
            size: image.size(),
            image: Some(image.image.clone()),
            has_nested_virtualization: image.has_nested_virtualization,
        };
        let mut guest = Guest::from_state(config, state);
        let started = match guest.start_unit(units).await {
            Ok(()) => tokio::select! {
                started = guest.start_vm(image, config.guest_store_mb) => started,
                () = stop.cancelled() => Err(anyhow!("the guest pool stopped during the boot")),
            },
            Err(e) => Err(e),
        };
        match started {
            Ok(()) => Ok(guest),
            Err(e) => {
                let error = GuestBootError(format!("{e:#}"));
                guest.teardown(units).await;
                Err(error)
            }
        }
    }

    pub fn id(&self) -> &GuestId {
        &self.state.guest_id
    }

    pub fn state(&self) -> &GuestState {
        &self.state
    }

    pub fn dir(&self) -> &Path {
        &self.dir
    }

    pub fn vsock_socket(&self) -> PathBuf {
        self.state.api_socket.with_file_name(VSOCK_SOCKET)
    }

    pub fn console_tail(&self, max: u64) -> String {
        console_tail(
            &guest_supervisor_directory_path(self.id()).join(CONSOLE_LOG),
            max,
        )
        .map(|tail| String::from_utf8_lossy(&tail).into_owned())
        .unwrap_or_default()
    }

    pub async fn resume(&mut self) -> Result<()> {
        self.api.vm_resume().await
    }

    pub async fn is_paused(&self) -> bool {
        matches!(self.api.vm_info().await, Ok(info) if info.state == "Paused")
    }

    pub async fn plug(&mut self, plan: &PlugPlan) -> Result<PluggedDevices> {
        let mut plugged = PluggedDevices {
            groups: device_groups(&plan.units),
            ..PluggedDevices::default()
        };
        self.state.devices_held = plan
            .units
            .iter()
            .map(|(class, unit)| HeldDevice {
                class: class.clone(),
                unit: unit.key(),
            })
            .collect();
        self.save()?;

        self.plug_devices(&plan.units, &mut plugged).await?;
        self.plug_mounts(plan).await?;
        if let Some(network) = &plan.network {
            self.plug_network(network).await?;
        }
        Ok(plugged)
    }

    pub fn record_size(&mut self, size: GuestSize) -> Result<()> {
        self.state.size = size;
        self.save()
    }

    pub fn record_job<T: Serialize>(&mut self, job: &T) -> Result<()> {
        self.state.job = Some(serde_json::to_value(job)?);
        self.save()
    }

    pub async fn teardown(mut self, units: &GuestUnits) -> bool {
        self.control = None;
        let vfio = self
            .state
            .devices_held
            .iter()
            .filter(|held| held.unit.starts_with("vfio:"))
            .count();
        for n in 0..vfio {
            quiet(
                self.api.vm_remove_device(&vfio_id(n)).await,
                "remove a VFIO device",
            );
        }
        quiet(self.api.vm_shutdown().await, "shut down the guest");
        for bus_id in std::mem::take(&mut self.state.usb_bus_ids) {
            if let Err(e) = self.request(SupervisorRequest::UnbindUsb { bus_id }).await {
                warn!(guest = %self.state.guest_id, error = %e, "could not unbind a USB device");
            }
        }
        quiet(self.api.vmm_shutdown().await, "stop cloud-hypervisor");
        self.control = None;
        let stopped = match units.stop(&self.state.guest_id).await {
            Ok(()) => true,
            Err(e) => {
                warn!(guest = %self.state.guest_id, error = %e, "could not stop the guest unit");
                false
            }
        };
        remove_guest_dirs(&self.mounts, &self.dir, &self.state.per_job_dirs, stopped);
        stopped
    }

    async fn start_unit(&self, units: &GuestUnits) -> Result<()> {
        let sockets = self.dir.join(SOCKET_DIR);
        std::fs::create_dir(&sockets).with_context(|| format!("create {}", sockets.display()))?;
        give_hypervisor_group_access(&self.guests_dir, &sockets, 0o770)?;
        give_hypervisor_group_access(&self.guests_dir, &self.dir, 0o710)?;
        self.save()?;
        units.start(&self.state.guest_id).await
    }

    async fn start_vm(&mut self, image: &GuestImage, store_mb: u64) -> Result<()> {
        wait_until_socket_accepts_connections(&self.state.api_socket).await?;
        let store = create_writable_store(&self.dir, store_mb).await?;
        give_hypervisor_group_access(&self.guests_dir, &store, 0o660)?;

        let guest = &self.state.guest_id;
        self.api
            .vm_create(&vm_config(image, &self.dir, self.state.cid))
            .await?;
        self.api.vm_boot().await?;
        info!(%guest, "guest booted; waiting for its agent");
        drop(wait_ready(&self.vsock_socket(), GUEST_BOOT_TIMEOUT).await?);
        self.api.vm_pause().await?;
        info!(%guest, "warm guest paused");
        Ok(())
    }

    async fn plug_devices(
        &mut self,
        units: &[(String, DeviceUnit)],
        plugged: &mut PluggedDevices,
    ) -> Result<()> {
        let mut vfio = 0;
        let mut next_port = AGENT_RELAY_PORT_BASE;
        for (class, unit) in units {
            let handle = match unit {
                DeviceUnit::Vfio(bdf) => {
                    if self.connection().await?.version() >= FIRST_PREPARE_VFIO_VERSION {
                        self.request(SupervisorRequest::PrepareVfio { bdf: bdf.clone() })
                            .await?;
                    }
                    let path = format!("/sys/bus/pci/devices/{bdf}/");
                    let info = self.api.vm_add_device(&path, &vfio_id(vfio)).await?;
                    vfio += 1;
                    info.bdf
                }
                DeviceUnit::Kvm => "/dev/kvm".to_owned(),
                DeviceUnit::Dev(path) => {
                    let name = relay_name(class, &plugged.relays);
                    let guest_port = next_port;
                    next_port += 1;
                    self.request(SupervisorRequest::RelayDevice {
                        path: path.display().to_string(),
                        guest_port,
                    })
                    .await?;
                    plugged.relays.push(GuestRelay {
                        name: name.clone(),
                        port: guest_port,
                        kind: GuestRelayKind::Pty,
                    });
                    format!("/dev/gradient/{name}")
                }
                DeviceUnit::Usb(vendor_product) => {
                    let reply = self
                        .request(SupervisorRequest::BindUsb {
                            vendor_product: vendor_product.clone(),
                        })
                        .await?;
                    let SupervisorReply::UsbBound { bus_id } = reply else {
                        bail!("guest supervisor answered {reply:?} to a USB bind");
                    };
                    self.state.usb_bus_ids.push(bus_id.clone());
                    self.save()?;
                    plugged.usb_bus_ids.push(bus_id.clone());
                    bus_id
                }
            };
            plugged
                .guest_devices
                .entry(class.clone())
                .or_default()
                .push(handle);
        }

        if !plugged.usb_bus_ids.is_empty() {
            self.request(SupervisorRequest::RelayUsbip {
                guest_port: next_port,
            })
            .await?;
            plugged.relays.push(GuestRelay {
                name: "usbip".to_owned(),
                port: next_port,
                kind: GuestRelayKind::Tcp { listen: USBIP_PORT },
            });
        }
        self.state.relays = plugged.relays.iter().map(StoredRelay::from).collect();
        self.save()
    }

    async fn add_disk(&self, id: &str, path: &Path) -> Result<()> {
        give_hypervisor_group_access(&self.guests_dir, path, 0o660)?;
        self.api.vm_add_disk(path, id).await.map(drop)
    }

    async fn plug_mounts(&mut self, plan: &PlugPlan) -> Result<()> {
        self.add_disk(WORK_MOUNT_TAG, &plan.work_disk_image_path)
            .await?;
        for (mount, dir) in &plan.mounts {
            if mount.per_job {
                self.state.per_job_dirs.push(dir.clone());
                self.save()?;
            }
            self.add_mount(&mount.name, mount.read_only).await?;
            self.state.mounts.push(mount.name.clone());
            self.save()?;
        }
        Ok(())
    }

    async fn add_mount(&mut self, tag: &str, read_only: bool) -> Result<()> {
        let reply = self
            .request(SupervisorRequest::PrepareMount {
                tag: tag.to_owned(),
                read_only,
            })
            .await?;
        let SupervisorReply::MountSocket { path } = reply else {
            bail!("guest supervisor answered {reply:?} to a mount");
        };
        self.api
            .vm_add_fs(tag, Path::new(&path), &format!("fs-{tag}"))
            .await?;
        Ok(())
    }

    async fn plug_network(&mut self, network: &GuestNetwork) -> Result<()> {
        let cid = self.state.cid;
        let tap = format!("{TAP_PREFIX}{cid}");
        self.request(SupervisorRequest::PrepareTap {
            name: tap.clone(),
            bridge: self.bridge.clone(),
            guest_ipv4_address: Some(network.address.parse()?),
        })
        .await?;
        self.state.tap = Some(tap.clone());
        self.save()?;
        self.api.vm_add_net(&tap, &network.mac, "net0").await?;
        self.state.address = Some(network.address.clone());
        self.save()
    }

    async fn connection(&mut self) -> Result<&mut GuestConnection<UnixStream>> {
        let control = match self.control.take() {
            Some(control) => control,
            None => {
                let socket =
                    guest_supervisor_directory_path(&self.state.guest_id).join(CONTROL_SOCKET);
                let stream = UnixStream::connect(&socket)
                    .await
                    .with_context(|| format!("connect to {}", socket.display()))?;
                GuestConnection::agree(stream).await?
            }
        };
        Ok(self.control.insert(control))
    }

    async fn request(&mut self, request: SupervisorRequest) -> Result<SupervisorReply> {
        let control = self.connection().await?;
        control.send(&request).await?;
        match control.recv::<SupervisorReply>().await? {
            Some(SupervisorReply::Failed { message }) => Err(anyhow!(message)),
            Some(SupervisorReply::RejectedByConfiguration { message }) => {
                Err(GuestSupervisorHostConfigurationError(message).into())
            }
            Some(reply) => Ok(reply),
            None => {
                self.control = None;
                bail!("guest supervisor closed the control socket")
            }
        }
    }

    fn save(&self) -> Result<()> {
        write_state(&self.dir, &self.state)
    }
}

pub fn guest_mac(cid: u32) -> String {
    format!(
        "02:47:52:{:02x}:{:02x}:{:02x}",
        (cid >> 16) & 0xff,
        (cid >> 8) & 0xff,
        cid & 0xff
    )
}

pub fn device_groups(units: &[(String, DeviceUnit)]) -> Vec<String> {
    let groups: BTreeSet<&str> = units
        .iter()
        .flat_map(|(_, unit)| match unit {
            DeviceUnit::Kvm => &["kvm"][..],
            DeviceUnit::Vfio(_) => &["video", "render"][..],
            DeviceUnit::Dev(_) | DeviceUnit::Usb(_) => &["dialout"][..],
        })
        .copied()
        .collect();
    groups.into_iter().map(str::to_owned).collect()
}

pub fn remove_guest_dirs(
    mounts: &[MountConfig],
    dir: &Path,
    per_job_dirs: &[PathBuf],
    unit_stopped: bool,
) {
    if !unit_stopped {
        warn!(dir = %dir.display(), "keeping the guest directory of a unit that did not stop");
        return;
    }
    let per_job_dirs = per_job_dirs
        .iter()
        .map(PathBuf::as_path)
        .filter(|path| is_direct_child_of_per_job_mount_path(mounts, path));
    for dir in per_job_dirs.chain([dir]) {
        remove_dir_tree_with_owner_access(dir);
    }
}

pub(crate) fn delete_dirs_of_missing_guests(mounts: &[MountConfig], guests_dir: &Path) {
    for mount in mounts.iter().filter(|mount| mount.per_job) {
        let Ok(entries) = std::fs::read_dir(&mount.path) else {
            continue;
        };
        for entry in entries.flatten() {
            let name = entry.file_name();
            let is_guest_id = name
                .to_str()
                .is_some_and(|id| id.parse::<GuestId>().is_ok());
            if is_guest_id && !guests_dir.join(&name).exists() {
                remove_dir_tree_with_owner_access(&entry.path());
            }
        }
    }
}

fn remove_dir_tree_with_owner_access(dir: &Path) {
    let removed = match std::fs::remove_dir_all(dir) {
        Err(e) if e.kind() == std::io::ErrorKind::PermissionDenied => {
            let mut pending = vec![dir.to_owned()];
            while let Some(dir) = pending.pop() {
                let _ = std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700));
                let entries = std::fs::read_dir(&dir).into_iter().flatten().flatten();
                pending.extend(
                    entries
                        .filter(|entry| entry.file_type().is_ok_and(|kind| kind.is_dir()))
                        .map(|entry| entry.path()),
                );
            }
            std::fs::remove_dir_all(dir)
        }
        removed => removed,
    };
    if let Err(e) = removed
        && e.kind() != std::io::ErrorKind::NotFound
    {
        warn!(dir = %dir.display(), error = %e, "could not remove a guest directory");
    }
}

fn is_direct_child_of_per_job_mount_path(mounts: &[MountConfig], path: &Path) -> bool {
    let named = matches!(path.components().next_back(), Some(Component::Normal(_)));
    named
        && mounts
            .iter()
            .any(|mount| mount.per_job && path.parent() == Some(mount.path.as_path()))
}

fn relay_name(class: &str, relays: &[GuestRelay]) -> String {
    let taken = |name: &str| relays.iter().any(|relay| relay.name == name);
    if !taken(class) {
        return class.to_owned();
    }
    (1..)
        .map(|n| format!("{class}-{n}"))
        .find(|name| !taken(name))
        .unwrap_or_else(|| class.to_owned())
}

fn vfio_id(n: usize) -> String {
    format!("vfio-{n}")
}

async fn wait_until_socket_accepts_connections(socket: &Path) -> Result<()> {
    let deadline = tokio::time::Instant::now() + SOCKET_WAIT;
    loop {
        let refused = match connect_unix_socket_no_symlink(socket).await {
            Ok(_) => return Ok(()),
            Err(e) => e,
        };
        if tokio::time::Instant::now() >= deadline {
            bail!(
                "{} not usable within {}s ({refused:#})",
                socket.display(),
                SOCKET_WAIT.as_secs()
            );
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
}

fn quiet(result: Result<()>, what: &str) {
    if let Err(e) = result {
        debug!(error = %e, "could not {what}");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn scratch_mount(root: &Path) -> MountConfig {
        MountConfig {
            name: "scratch".to_owned(),
            projects: gradient_wire::host_resource_project_access::WorkerResourceProjectAccess::EveryProject,
            path: root.join("scratch"),
            read_only: false,
            per_job: true,
        }
    }

    #[test]
    fn the_state_file_stays_while_the_unit_is_still_running() {
        let root = tempfile::tempdir().unwrap();
        let mounts = [scratch_mount(root.path())];
        let dir = root.path().join("guest");
        let per_job = root.path().join("scratch").join("job");
        std::fs::create_dir(&dir).unwrap();
        std::fs::create_dir_all(&per_job).unwrap();
        std::fs::write(dir.join("state.json"), "{}").unwrap();

        remove_guest_dirs(&mounts, &dir, std::slice::from_ref(&per_job), false);
        assert!(dir.join("state.json").exists());
        assert!(per_job.exists());

        remove_guest_dirs(&mounts, &dir, std::slice::from_ref(&per_job), true);
        assert!(!dir.exists());
        assert!(!per_job.exists());
    }

    #[test]
    fn test_guest_cleanup_deletes_only_direct_per_job_directories_below_configured_mount_and_keeps_other_recorded_paths()
     {
        let root = tempfile::tempdir().unwrap();
        let mounts = [scratch_mount(root.path())];
        let dir = root.path().join("guest");
        let elsewhere = root.path().join("etc");
        let nested = root.path().join("scratch").join("a").join("b");
        std::fs::create_dir(&dir).unwrap();
        std::fs::create_dir(&elsewhere).unwrap();
        std::fs::create_dir_all(&nested).unwrap();
        let recorded = [
            elsewhere.clone(),
            nested.clone(),
            root.path().join("scratch"),
            root.path().join("scratch").join(".."),
        ];

        remove_guest_dirs(&mounts, &dir, &recorded, true);

        assert!(!dir.exists());
        assert!(elsewhere.exists());
        assert!(nested.exists());
        assert!(root.path().join("scratch").exists());
    }

    #[test]
    fn a_job_directory_without_permissions_and_directories_of_missing_guests_are_deleted() {
        let root = tempfile::tempdir().unwrap();
        let mounts = [scratch_mount(root.path())];
        let guests_dir = root.path().join("guests");
        let scratch = root.path().join("scratch");
        let (live, missing) = (GuestId::new().to_string(), GuestId::new().to_string());
        for path in [
            guests_dir.join(&live),
            scratch.join(&live),
            scratch.join("not-a-guest"),
            scratch.join(&missing).join("closed").join("inner"),
        ] {
            std::fs::create_dir_all(path).unwrap();
        }
        let closed = scratch.join(&missing).join("closed");
        for (path, mode) in [(closed.join("inner"), 0o000), (closed, 0o555)] {
            std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode)).unwrap();
        }

        delete_dirs_of_missing_guests(&mounts, &guests_dir);

        assert!(!scratch.join(&missing).exists());
        assert!(scratch.join(&live).exists());
        assert!(scratch.join("not-a-guest").exists());
    }

    #[test]
    fn device_groups_follow_the_plugged_kinds() {
        let units = [
            ("kvm".to_owned(), DeviceUnit::Kvm),
            (
                "gpu:h100".to_owned(),
                DeviceUnit::Vfio("0000:17:00.0".into()),
            ),
            (
                "gpu:h100".to_owned(),
                DeviceUnit::Vfio("0000:18:00.0".into()),
            ),
        ];
        assert_eq!(device_groups(&units), ["kvm", "render", "video"]);
    }
}
