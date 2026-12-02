//! NetworkManager objects on the system bus.

use std::collections::HashMap;
use std::time::Duration;

use anyhow::Context;
use anyhow::ensure;
use zbus::Connection;
use zbus::OwnedObjectPath;
use zbus::OwnedVariant;
use zbus::Proxy;
use zbus::Variant;
use zbus::names::OwnedUniqueName;
use zbus::proxy::CacheProperties;

pub(crate) const MANAGER: &str = "org.freedesktop.NetworkManager";
pub(crate) const MANAGER_PATH: &str = "/org/freedesktop/NetworkManager";
pub(crate) const DEVICE: &str = "org.freedesktop.NetworkManager.Device";
pub(crate) const WIRED: &str = "org.freedesktop.NetworkManager.Device.Wired";
pub(crate) const WIRELESS: &str = "org.freedesktop.NetworkManager.Device.Wireless";
pub(crate) const ACCESS_POINT: &str = "org.freedesktop.NetworkManager.AccessPoint";
pub(crate) const ACTIVE: &str = "org.freedesktop.NetworkManager.Connection.Active";
pub(crate) const SETTINGS: &str = "org.freedesktop.NetworkManager.Settings";
pub(crate) const SETTINGS_PATH: &str = "/org/freedesktop/NetworkManager/Settings";
pub(crate) const PROFILE: &str = "org.freedesktop.NetworkManager.Settings.Connection";
pub(crate) const IP4: &str = "org.freedesktop.NetworkManager.IP4Config";
pub(crate) const IP6: &str = "org.freedesktop.NetworkManager.IP6Config";

pub(crate) type Properties = HashMap<String, OwnedVariant>;
pub(crate) type Settings = HashMap<String, Properties>;
pub(crate) type Options = HashMap<&'static str, Variant<'static>>;

pub(crate) struct NetworkManager {
    connection: Connection,
    owner: OwnedUniqueName,
}

impl NetworkManager {
    pub(crate) async fn connect() -> anyhow::Result<Self> {
        let connection = zbus::connection::Builder::system()
            .method_timeout(Duration::from_secs(5))
            .build()
            .await
            .context("failed to connect to the system bus")?;
        let owner = zbus::fdo::DBusProxy::new(&connection)
            .await?
            .get_name_owner(MANAGER.try_into()?)
            .await
            .context("NetworkManager is unavailable")?;
        Ok(Self { connection, owner })
    }

    pub(crate) fn connection(&self) -> &Connection {
        &self.connection
    }

    pub(crate) async fn proxy<'a>(
        &'a self,
        path: &'a str,
        interface: &'static str,
    ) -> zbus::Result<Proxy<'a>> {
        zbus::proxy::Builder::<Proxy>::new(&self.connection)
            .destination(self.owner.as_str())
            .path(path)
            .interface(interface)
            .cache_properties(CacheProperties::No)
            .build()
            .await
    }

    pub(crate) async fn manager(&self) -> zbus::Result<Proxy<'_>> {
        self.proxy(MANAGER_PATH, MANAGER).await
    }

    pub(crate) async fn device(&self, name: &str) -> anyhow::Result<OwnedObjectPath> {
        let path: OwnedObjectPath = self
            .manager()
            .await?
            .call("GetDeviceByIpIface", &(name,))
            .await
            .with_context(|| format!("NetworkManager does not manage interface {name}"))?;
        let actual: String = self
            .proxy(path.as_str(), DEVICE)
            .await?
            .get_property("Interface")
            .await?;
        ensure!(
            actual == name,
            "NetworkManager resolved a different interface"
        );
        Ok(path)
    }

    pub(crate) async fn assert_device(
        &self,
        path: &OwnedObjectPath,
        expected_type: u32,
    ) -> anyhow::Result<()> {
        let device = self.proxy(path.as_str(), DEVICE).await?;
        ensure!(
            device.get_property::<bool>("Managed").await?,
            "NetworkManager does not manage this interface"
        );
        ensure!(
            device.get_property::<u32>("DeviceType").await? == expected_type,
            "The interface has a different link type"
        );
        Ok(())
    }

    pub(crate) async fn checkpoint(
        &self,
        device: &OwnedObjectPath,
        seconds: u32,
    ) -> anyhow::Result<OwnedObjectPath> {
        self.manager()
            .await?
            .call("CheckpointCreate", &(vec![device], seconds, 0_u32))
            .await
            .context("failed to create a NetworkManager checkpoint")
    }

    pub(crate) async fn rollback(
        &self,
        checkpoint: &OwnedObjectPath,
        device: &OwnedObjectPath,
    ) -> anyhow::Result<()> {
        let outcome: HashMap<String, u32> = self
            .manager()
            .await?
            .call("CheckpointRollback", &(checkpoint,))
            .await?;
        ensure!(
            outcome.get(device.as_str()) == Some(&0),
            "NetworkManager could not restore the interface"
        );
        Ok(())
    }
}

pub(crate) fn read_value<T>(map: &Properties, key: &str) -> Option<T>
where
    T: TryFrom<OwnedVariant>,
{
    T::try_from(map.get(key)?.try_clone().ok()?).ok()
}

pub(crate) fn value<'a>(value: impl Into<Variant<'a>>) -> anyhow::Result<OwnedVariant> {
    Ok(value.into().try_into()?)
}

/// Retain the D-Bus error name without returning settings or secrets echoed by the
/// service.
pub(crate) fn profile_error(message: &str, error: zbus::Error) -> anyhow::Error {
    match error {
        zbus::Error::MethodError(name, _, _) => anyhow::anyhow!("{message} ({name})"),
        _ => anyhow::anyhow!("{message} (D-Bus request failed)"),
    }
}
