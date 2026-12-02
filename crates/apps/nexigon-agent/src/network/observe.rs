//! Observe interface, IP, Wi-Fi, and cellular state.

use std::collections::BTreeMap;
use std::collections::HashMap;
use std::net::Ipv6Addr;
use std::time::Duration;

use anyhow::Context;
use anyhow::ensure;
use nexigon_api::types::network::NetworkAccessPoint;
use nexigon_api::types::network::NetworkAddress;
use nexigon_api::types::network::NetworkConnectivity;
use nexigon_api::types::network::NetworkInterface;
use nexigon_api::types::network::NetworkInterfaceKind;
use nexigon_api::types::network::NetworkLinkState;
use nexigon_api::types::network::NetworkRoute;
use nexigon_api::types::network::NetworkScanResult;
use nexigon_api::types::network::NetworkWifiSecurity;
use nexigon_api::types::network::NetworkWifiSignal;
use tokio::time::sleep;
use tracing::debug;
use zbus::OwnedObjectPath;
use zbus::Proxy;

use super::bus::ACCESS_POINT;
use super::bus::ACTIVE;
use super::bus::DEVICE;
use super::bus::IP4;
use super::bus::IP6;
use super::bus::NetworkManager;
use super::bus::Options;
use super::bus::Properties;
use super::bus::WIRED;
use super::bus::WIRELESS;
use super::bus::read_value;
use super::profiles::OwnedProfile;

pub(crate) struct Observation {
    pub(crate) connectivity: NetworkConnectivity,
    pub(crate) interfaces: Vec<NetworkInterface>,
    pub(crate) error: Option<String>,
}

pub(crate) async fn interfaces(
    nm: &NetworkManager,
    protected: &[String],
    profiles: &BTreeMap<String, OwnedProfile>,
) -> anyhow::Result<Observation> {
    let manager = nm.manager().await?;
    let paths: Vec<OwnedObjectPath> = manager.call("GetDevices", &()).await?;
    let connectivity = match manager.get_property::<u32>("Connectivity").await? {
        1 => NetworkConnectivity::None,
        2 => NetworkConnectivity::Portal,
        3 => NetworkConnectivity::Limited,
        4 => NetworkConnectivity::Full,
        _ => NetworkConnectivity::Unknown,
    };
    let mut failures = Vec::new();
    let modems = match modem_signals(nm).await {
        Ok(modems) => modems,
        Err(error) => {
            failures.push(format!("Could not read ModemManager signals: {error:#}"));
            HashMap::new()
        }
    };
    let mut result = Vec::new();
    for path in paths {
        match interface(nm, &path, protected, &modems, profiles, &mut failures).await {
            Ok(interface) => result.push(interface),
            Err(error) => failures.push(format!(
                "Could not read network interface {path}: {error:#}"
            )),
        }
    }
    result.sort_by(|a, b| a.name.cmp(&b.name));
    Ok(Observation {
        connectivity,
        interfaces: result,
        error: (!failures.is_empty()).then(|| failures.join("\n")),
    })
}

pub(crate) async fn scan(nm: &NetworkManager, name: &str) -> anyhow::Result<NetworkScanResult> {
    let path = nm.device(name).await?;
    nm.assert_device(&path, 2).await?;
    let wireless = nm.proxy(path.as_str(), WIRELESS).await?;
    let previous: i64 = wireless.get_property("LastScan").await?;
    wireless
        .call::<_, _, ()>("RequestScan", &(Options::new(),))
        .await
        .context("NetworkManager rejected the Wi-Fi scan")?;
    tokio::time::timeout(Duration::from_secs(20), async {
        while wireless.get_property::<i64>("LastScan").await? <= previous {
            sleep(Duration::from_millis(250)).await;
        }
        Ok::<_, zbus::Error>(())
    })
    .await
    .context("Wi-Fi scan did not finish in time")??;
    let paths: Vec<OwnedObjectPath> = wireless.call("GetAccessPoints", &()).await?;
    let mut networks = BTreeMap::new();
    for path in paths {
        // An AP may expire after GetAccessPoints listed it.
        match access_point(nm, &path).await {
            Ok(ap) if !ap.ssid.is_empty() => {
                let key = (ap.ssid.clone(), ap.security.clone());
                networks
                    .entry(key)
                    .and_modify(|current: &mut NetworkAccessPoint| {
                        current.strength = current.strength.max(ap.strength);
                    })
                    .or_insert(ap);
            }
            Ok(_) => {}
            Err(error) => debug!(%path, %error, "could not read Wi-Fi access point"),
        }
    }
    let mut networks: Vec<_> = networks.into_values().collect();
    networks.sort_by_key(|ap| std::cmp::Reverse(ap.strength));
    Ok(NetworkScanResult::new(networks.into()))
}

async fn interface(
    nm: &NetworkManager,
    path: &OwnedObjectPath,
    protected: &[String],
    modems: &HashMap<String, u8>,
    profiles: &BTreeMap<String, OwnedProfile>,
    failures: &mut Vec<String>,
) -> anyhow::Result<NetworkInterface> {
    let device = nm.proxy(path.as_str(), DEVICE).await?;
    let name: String = device.get_property("Interface").await?;
    let kind = match device.get_property::<u32>("DeviceType").await? {
        1 => NetworkInterfaceKind::Ethernet,
        2 => NetworkInterfaceKind::Wifi,
        8 => NetworkInterfaceKind::Cellular,
        _ => NetworkInterfaceKind::Other,
    };
    let state = match device.get_property::<u32>("State").await? {
        10 => NetworkLinkState::Unmanaged,
        20 => NetworkLinkState::Unavailable,
        30 => NetworkLinkState::Disconnected,
        40..=90 => NetworkLinkState::Connecting,
        100 => NetworkLinkState::Connected,
        110 => NetworkLinkState::Disconnecting,
        120 => NetworkLinkState::Failed,
        _ => NetworkLinkState::Unknown,
    };
    let carrier = if kind == NetworkInterfaceKind::Ethernet {
        let wired = nm.proxy(path.as_str(), WIRED).await?;
        Some(wired.get_property("Carrier").await?)
    } else {
        None
    };
    let wifi = if kind == NetworkInterfaceKind::Wifi {
        let wireless = nm.proxy(path.as_str(), WIRELESS).await?;
        let ap: OwnedObjectPath = wireless.get_property("ActiveAccessPoint").await?;
        if ap.as_str() == "/" {
            None
        } else {
            let ap = access_point(nm, &ap).await?;
            Some(NetworkWifiSignal::new(ap.ssid, ap.strength))
        }
    } else {
        None
    };
    let cellular_signal = if kind == NetworkInterfaceKind::Cellular {
        let ip_interface: String = device.get_property("IpInterface").await?;
        modems
            .get(&name)
            .or_else(|| modems.get(&ip_interface))
            .copied()
    } else {
        None
    };
    let active: OwnedObjectPath = device.get_property("ActiveConnection").await?;
    let connection_id = if active.as_str() == "/" {
        None
    } else {
        let path: OwnedObjectPath = nm
            .proxy(active.as_str(), ACTIVE)
            .await?
            .get_property("Connection")
            .await?;
        profiles
            .iter()
            .find(|(_, profile)| profile.path == path)
            .map(|(id, _)| id.clone().into())
    };
    let mut result = NetworkInterface::new(
        name.clone(),
        kind,
        state,
        protected.contains(&name),
        Default::default(),
        Default::default(),
        Default::default(),
    )
    .with_connection_id(connection_id)
    .with_carrier(carrier)
    .with_wifi(wifi)
    .with_cellular_signal(cellular_signal);
    for ipv6 in [false, true] {
        if let Err(error) = read_ip(nm, &device, ipv6, &mut result).await {
            let protocol = if ipv6 { "IPv6" } else { "IPv4" };
            failures.push(format!(
                "Could not fully report {protocol} settings for {name}: {error:#}"
            ));
        }
    }
    Ok(result)
}

async fn read_ip(
    nm: &NetworkManager,
    device: &Proxy<'_>,
    ipv6: bool,
    result: &mut NetworkInterface,
) -> anyhow::Result<()> {
    let path: OwnedObjectPath = device
        .get_property(if ipv6 { "Ip6Config" } else { "Ip4Config" })
        .await?;
    if path.as_str() == "/" {
        return Ok(());
    }
    let ip = nm
        .proxy(path.as_str(), if ipv6 { IP6 } else { IP4 })
        .await?;
    let mut invalid = false;
    for entry in ip.get_property::<Vec<Properties>>("AddressData").await? {
        if let Some((address, prefix)) = ip_prefix(&entry, "address") {
            result.addresses.push(NetworkAddress::new(address, prefix));
        } else {
            invalid = true;
        }
    }
    for entry in ip.get_property::<Vec<Properties>>("RouteData").await? {
        if let Some((destination, prefix)) = ip_prefix(&entry, "dest") {
            result.routes.push(
                NetworkRoute::new(destination, prefix)
                    .with_next_hop(read_value::<String>(&entry, "next-hop").map(Into::into))
                    .with_metric(read_value(&entry, "metric")),
            );
        } else {
            invalid = true;
        }
    }
    if ipv6 {
        let nameservers = ip.get_property::<Vec<Vec<u8>>>("Nameservers").await?;
        for bytes in nameservers {
            match <[u8; 16]>::try_from(bytes) {
                Ok(address) => result.dns.push(Ipv6Addr::from(address).to_string().into()),
                Err(_) => invalid = true,
            }
        }
    } else {
        let nameservers = ip.get_property::<Vec<Properties>>("NameserverData").await?;
        for entry in nameservers {
            if let Some(server) = read_value::<String>(&entry, "uri")
                .or_else(|| read_value::<String>(&entry, "address"))
            {
                result.dns.push(server.into());
            } else {
                invalid = true;
            }
        }
    }
    ensure!(!invalid, "NetworkManager returned malformed IP data");
    Ok(())
}

fn ip_prefix(entry: &Properties, key: &str) -> Option<(String, u8)> {
    let address = read_value(entry, key)?;
    let prefix = u8::try_from(read_value::<u32>(entry, "prefix")?).ok()?;
    Some((address, prefix))
}

async fn access_point(
    nm: &NetworkManager,
    path: &OwnedObjectPath,
) -> anyhow::Result<NetworkAccessPoint> {
    let ap = nm.proxy(path.as_str(), ACCESS_POINT).await?;
    let ssid = ap.get_property::<Vec<u8>>("Ssid").await?;
    let strength = ap.get_property("Strength").await?;
    let flags: u32 = ap.get_property("Flags").await?;
    let rsn: u32 = ap.get_property("RsnFlags").await?;
    let wpa: u32 = ap.get_property("WpaFlags").await?;
    let mut security = Vec::new();
    if flags & 1 == 0 && wpa == 0 && rsn == 0 {
        security.push(NetworkWifiSecurity::Open);
    }
    if rsn & 0x100 != 0 {
        security.push(NetworkWifiSecurity::Wpa2Personal);
    }
    if rsn & 0x400 != 0 {
        security.push(NetworkWifiSecurity::Wpa3Personal);
    }
    Ok(NetworkAccessPoint::new(
        String::from_utf8_lossy(&ssid).into_owned(),
        strength,
        security.into(),
    ))
}

async fn modem_signals(nm: &NetworkManager) -> anyhow::Result<HashMap<String, u8>> {
    const SERVICE: &str = "org.freedesktop.ModemManager1";
    const MODEM: &str = "org.freedesktop.ModemManager1.Modem";
    let dbus = zbus::fdo::DBusProxy::new(nm.connection()).await?;
    if !dbus.name_has_owner(SERVICE.try_into()?).await? {
        return Ok(HashMap::new());
    }
    let objects = zbus::fdo::ObjectManagerProxy::builder(nm.connection())
        .destination(SERVICE)
        .path("/org/freedesktop/ModemManager1")
        .build()
        .await?
        .get_managed_objects()
        .await?;
    let mut signals = HashMap::new();
    for interfaces in objects.into_values() {
        let Some(modem) = interfaces.get(MODEM) else {
            continue;
        };
        let Some(signal) = modem.get("SignalQuality") else {
            continue;
        };
        let (quality, _recent) = <(u32, bool)>::try_from(signal.try_clone()?)?;
        let quality = u8::try_from(quality.min(100))?;
        if let Some(ports) = modem.get("Ports") {
            for (name, _kind) in <Vec<(String, u32)>>::try_from(ports.try_clone()?)? {
                signals.insert(name, quality);
            }
        }
    }
    Ok(signals)
}
