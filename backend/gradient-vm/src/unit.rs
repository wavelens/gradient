/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use std::time::Duration;

use anyhow::{Context, Result, bail};
use zbus::OwnedObjectPath;

use crate::state::GuestId;

const UNIT_PREFIX: &str = "gradient-guest@";
const UNIT_SUFFIX: &str = ".service";
const STOP_WAIT: Duration = Duration::from_secs(120);

type UnitStatus = (
    String,
    String,
    String,
    String,
    String,
    String,
    OwnedObjectPath,
    u32,
    String,
    OwnedObjectPath,
);

#[zbus::proxy(
    interface = "org.freedesktop.systemd1.Manager",
    default_service = "org.freedesktop.systemd1",
    default_path = "/org/freedesktop/systemd1"
)]
trait SystemdManager {
    fn start_unit(&self, name: &str, mode: &str) -> zbus::Result<OwnedObjectPath>;

    fn stop_unit(&self, name: &str, mode: &str) -> zbus::Result<OwnedObjectPath>;

    fn get_unit(&self, name: &str) -> zbus::Result<OwnedObjectPath>;

    fn list_units_by_patterns(
        &self,
        states: &[&str],
        patterns: &[&str],
    ) -> zbus::Result<Vec<UnitStatus>>;
}

#[zbus::proxy(
    interface = "org.freedesktop.systemd1.Service",
    default_service = "org.freedesktop.systemd1"
)]
trait SystemdService {
    #[zbus(property)]
    fn control_group(&self) -> zbus::Result<String>;
}

pub fn unit_name(id: &GuestId) -> String {
    format!("{UNIT_PREFIX}{id}{UNIT_SUFFIX}")
}

pub fn guest_id_of(unit: &str) -> Option<GuestId> {
    unit.strip_prefix(UNIT_PREFIX)?
        .strip_suffix(UNIT_SUFFIX)?
        .parse()
        .ok()
}

#[derive(Clone)]
pub struct SystemdUnitControl {
    manager: SystemdManagerProxy<'static>,
}

impl SystemdUnitControl {
    pub async fn connect() -> Result<Self> {
        let bus = zbus::Connection::system()
            .await
            .context("connect to the system bus")?;
        let manager = SystemdManagerProxy::new(&bus).await?;
        Ok(Self { manager })
    }

    pub async fn start(&self, name: &str) -> Result<()> {
        self.manager
            .start_unit(name, "fail")
            .await
            .with_context(|| format!("start {name}"))?;
        Ok(())
    }

    pub async fn stop(&self, name: &str) -> Result<()> {
        match self.manager.stop_unit(name, "replace").await {
            Ok(_) => {}
            Err(zbus::Error::MethodError(error, _, _))
                if error.as_str() == "org.freedesktop.systemd1.NoSuchUnit" =>
            {
                return Ok(());
            }
            Err(e) => return Err(e).with_context(|| format!("stop {name}")),
        }
        self.wait_inactive(name).await
    }

    pub async fn cgroup_path(&self, name: &str) -> Result<String> {
        let unit = self
            .manager
            .get_unit(name)
            .await
            .with_context(|| format!("look up {name}"))?;
        SystemdServiceProxy::builder(self.manager.inner().connection())
            .path(unit)
            .build()
            .await?
            .control_group()
            .await
            .with_context(|| format!("read the cgroup of {name}"))
    }

    pub async fn list(&self, pattern: &str) -> Result<Vec<(String, bool)>> {
        let units = self
            .manager
            .list_units_by_patterns(&[], &[pattern])
            .await
            .with_context(|| format!("list the units {pattern}"))?;
        Ok(units
            .into_iter()
            .map(|unit| {
                let active = is_active(&unit.3);
                (unit.0, active)
            })
            .collect())
    }

    async fn wait_inactive(&self, name: &str) -> Result<()> {
        let deadline = tokio::time::Instant::now() + STOP_WAIT;
        loop {
            let units = self.manager.list_units_by_patterns(&[], &[name]).await?;
            if !units.iter().any(|unit| is_active(&unit.3)) {
                return Ok(());
            }
            if tokio::time::Instant::now() >= deadline {
                bail!("{name} still active after {}s", STOP_WAIT.as_secs());
            }
            tokio::time::sleep(Duration::from_millis(200)).await;
        }
    }
}

#[derive(Clone)]
pub struct GuestUnits {
    units: SystemdUnitControl,
}

impl GuestUnits {
    pub async fn connect() -> Result<Self> {
        Ok(Self {
            units: SystemdUnitControl::connect().await?,
        })
    }

    pub async fn start(&self, id: &GuestId) -> Result<()> {
        self.units.start(&unit_name(id)).await
    }

    pub async fn stop(&self, id: &GuestId) -> Result<()> {
        self.units.stop(&unit_name(id)).await
    }

    pub async fn list(&self) -> Result<Vec<(GuestId, bool)>> {
        let units = self
            .units
            .list(&format!("{UNIT_PREFIX}*{UNIT_SUFFIX}"))
            .await?;
        Ok(units
            .into_iter()
            .filter_map(|(name, active)| Some((guest_id_of(&name)?, active)))
            .collect())
    }
}

fn is_active(active_state: &str) -> bool {
    matches!(
        active_state,
        "active" | "activating" | "reloading" | "deactivating"
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_unit_name_maps_back_to_its_guest() {
        let id = GuestId::new();
        assert_eq!(guest_id_of(&unit_name(&id)), Some(id));
    }

    #[test]
    fn foreign_units_are_not_guests() {
        let id = GuestId::new();
        for unit in [
            "gradient-guest@.service".to_owned(),
            "gradient-guest@xyz.service".to_owned(),
            "gradient-worker.service".to_owned(),
            format!("gradient-guest-{id}.service"),
            format!("gradient-guest@{id}.socket"),
        ] {
            assert_eq!(guest_id_of(&unit), None, "{unit}");
        }
    }
}
