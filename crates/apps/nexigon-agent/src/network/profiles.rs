//! Translate desired connections to NetworkManager settings and track ownership.

use std::collections::BTreeMap;
use std::collections::HashMap;
use std::net::IpAddr;
use std::net::Ipv4Addr;
use std::net::Ipv6Addr;

use anyhow::Context;
use anyhow::ensure;
use nexigon_api::types::network::NetworkConnection;
use nexigon_api::types::network::NetworkIp;
use nexigon_api::types::network::NetworkLink;
use nexigon_api::types::network::NetworkWifiSecurity;
use zbus::OwnedObjectPath;

use super::bus::NetworkManager;
use super::bus::Options;
use super::bus::PROFILE;
use super::bus::Properties;
use super::bus::SETTINGS;
use super::bus::SETTINGS_PATH;
use super::bus::Settings;
use super::bus::profile_error;
use super::bus::read_value;
use super::bus::value;

const OWNER_ID: &str = "dev.nexigon.network.id";
const DESIRED: &str = "dev.nexigon.network.connection";
const TO_DISK: u32 = 0x1;
const NO_REAPPLY: u32 = 0x40;

pub(crate) struct OwnedProfile {
    pub(crate) path: OwnedObjectPath,
    pub(crate) config: NetworkConnection,
}

impl OwnedProfile {
    pub(crate) async fn matching_secret(
        &self,
        nm: &NetworkManager,
        secret: Option<&str>,
    ) -> anyhow::Result<bool> {
        let Some(secret) = secret else {
            return Ok(true);
        };
        let proxy = nm.proxy(self.path.as_str(), PROFILE).await?;
        let secrets: Settings = proxy
            .call("GetSecrets", &("802-11-wireless-security",))
            .await
            .map_err(|error| profile_error("Could not read the saved Wi-Fi credential", error))?;
        let saved: Option<String> = secrets
            .get("802-11-wireless-security")
            .and_then(|security| read_value(security, "psk"));
        Ok(saved.as_deref() == Some(secret))
    }

    pub(crate) async fn delete(&self, nm: &NetworkManager) -> anyhow::Result<()> {
        nm.proxy(self.path.as_str(), PROFILE)
            .await?
            .call::<_, _, ()>("Delete", &())
            .await
            .context("could not delete the previous connection profile")
    }
}

pub(crate) async fn owned(nm: &NetworkManager) -> anyhow::Result<BTreeMap<String, OwnedProfile>> {
    let settings = nm.proxy(SETTINGS_PATH, SETTINGS).await?;
    let paths: Vec<OwnedObjectPath> = settings.call("ListConnections", &()).await?;
    let mut connections = BTreeMap::new();
    for path in paths {
        let proxy = nm.proxy(path.as_str(), PROFILE).await?;
        let profile: Settings = proxy.call("GetSettings", &()).await?;
        let Some(user) = profile
            .get("user")
            .and_then(|values| read_value::<HashMap<String, String>>(values, "data"))
        else {
            continue;
        };
        let Some(id) = user.get(OWNER_ID) else {
            continue;
        };
        // Volatile trial profiles never become a source of committed state.
        if proxy.get_property::<bool>("Unsaved").await? {
            continue;
        }
        let config: NetworkConnection = serde_json::from_str(
            user.get(DESIRED)
                .context("owned profile has no connection metadata")?,
        )
        .context("owned profile has invalid connection metadata")?;
        let interface = profile
            .get("connection")
            .and_then(|settings| read_value::<String>(settings, "interface-name"));
        ensure!(
            interface.as_deref() == Some(config.interface.as_str()),
            "An owned connection profile is bound to an unexpected interface"
        );
        ensure!(
            connections
                .insert(id.clone(), OwnedProfile { path, config })
                .is_none(),
            "Multiple NetworkManager profiles claim connection {id}"
        );
    }
    Ok(connections)
}

pub(crate) fn link_type(link: &NetworkLink) -> u32 {
    match link {
        NetworkLink::Ethernet => 1,
        NetworkLink::Wifi(_) => 2,
    }
}

pub(crate) fn render(
    name: &str,
    config: &NetworkConnection,
    secret: Option<&str>,
) -> anyhow::Result<Settings> {
    ensure!(
        (1..=64).contains(&name.len())
            && name
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || b"-_.".contains(&byte)),
        "Connection IDs must be 1 to 64 letters, digits, periods, underscores, or hyphens"
    );
    let priority = config.priority.unwrap_or_default();
    ensure!(
        (-999..=999).contains(&priority),
        "Priority must be between -999 and 999"
    );
    let mut settings = Settings::new();
    let mut connection = Properties::from([
        ("id".into(), value(format!("Nexigon {name}"))?),
        ("interface-name".into(), value(config.interface.as_str())?),
        ("autoconnect".into(), value(false)?),
        ("autoconnect-priority".into(), value(priority)?),
    ]);
    let kind = match &config.link {
        NetworkLink::Ethernet => {
            settings.insert("802-3-ethernet".into(), Properties::new());
            "802-3-ethernet"
        }
        NetworkLink::Wifi(wifi) => {
            ensure!(
                (1..=32).contains(&wifi.ssid.len()),
                "Wi-Fi names must be 1 to 32 bytes"
            );
            settings.insert(
                "802-11-wireless".into(),
                Properties::from([
                    ("ssid".into(), value(wifi.ssid.as_bytes().to_vec())?),
                    ("mode".into(), value("infrastructure")?),
                ]),
            );
            let authentication = match wifi.security {
                NetworkWifiSecurity::Open => None,
                NetworkWifiSecurity::Wpa2Personal => {
                    let secret = secret.context("This Wi-Fi connection needs a passphrase")?;
                    let psk = secret.len() == 64 && secret.bytes().all(|b| b.is_ascii_hexdigit());
                    ensure!(
                        psk || ((8..=63).contains(&secret.len()) && secret.is_ascii()),
                        "WPA2 requires an 8 to 63 byte ASCII passphrase or a 64-digit hexadecimal key"
                    );
                    Some(("wpa-psk", secret, None))
                }
                NetworkWifiSecurity::Wpa3Personal => {
                    let secret = secret
                        .filter(|secret| !secret.is_empty())
                        .context("WPA3 requires a passphrase")?;
                    Some(("sae", secret, Some(3_i32)))
                }
            };
            if let Some((key_mgmt, secret, pmf)) = authentication {
                let mut security = Properties::from([
                    ("key-mgmt".into(), value(key_mgmt)?),
                    ("psk".into(), value(secret)?),
                    ("proto".into(), value(vec!["rsn"])?),
                ]);
                if let Some(pmf) = pmf {
                    security.insert("pmf".into(), value(pmf)?);
                }
                settings.insert("802-11-wireless-security".into(), security);
            }
            "802-11-wireless"
        }
    };
    connection.insert("type".into(), value(kind)?);
    settings.insert("connection".into(), connection);
    settings.insert("ipv4".into(), ip_settings(config.ipv4.as_ref(), false)?);
    settings.insert("ipv6".into(), ip_settings(config.ipv6.as_ref(), true)?);
    ensure!(
        !(matches!(config.ipv4, Some(NetworkIp::Disabled))
            && matches!(config.ipv6, Some(NetworkIp::Disabled))),
        "Enable at least one IP address family"
    );
    let data = HashMap::from([
        (OWNER_ID.to_owned(), name.to_owned()),
        (DESIRED.to_owned(), serde_json::to_string(config)?),
    ]);
    settings.insert(
        "user".into(),
        Properties::from([("data".into(), value(data)?)]),
    );
    Ok(settings)
}

pub(crate) async fn persist(
    nm: &NetworkManager,
    path: &OwnedObjectPath,
    mut settings: Settings,
) -> anyhow::Result<()> {
    let connection = settings
        .get_mut("connection")
        .expect("profile settings include the connection section");
    connection.insert("autoconnect".into(), value(true)?);
    let proxy = nm.proxy(path.as_str(), PROFILE).await?;
    // NetworkManager assigns the trial UUID. Keep it when saving the profile.
    let actual: Settings = proxy.call("GetSettings", &()).await?;
    let uuid = actual
        .get("connection")
        .and_then(|settings| read_value::<String>(settings, "uuid"))
        .context("NetworkManager returned a trial profile without a UUID")?;
    connection.insert("uuid".into(), value(uuid)?);
    proxy
        .call::<_, _, Properties>("Update2", &(settings, TO_DISK | NO_REAPPLY, Options::new()))
        .await
        .map_err(|error| {
            profile_error("NetworkManager could not save the verified profile", error)
        })?;
    Ok(())
}

pub(crate) async fn delete_trial_profile(nm: &NetworkManager, path: &OwnedObjectPath) {
    // Cleanup is limited to this operation's profile. The global checkpoint
    // delete flag would also delete unrelated profiles created during the trial.
    let result = async {
        nm.proxy(path.as_str(), PROFILE)
            .await?
            .call::<_, _, ()>("Delete", &())
            .await
    }
    .await;
    if let Err(error) = result {
        // NetworkManager may have already deleted the volatile connection.
        tracing::debug!(%error, "could not remove the trial network profile");
    }
}

fn ip_settings(ip: Option<&NetworkIp>, ipv6: bool) -> anyhow::Result<Properties> {
    let mut settings = Properties::new();
    let method = match ip {
        Some(NetworkIp::Disabled) => "disabled",
        Some(NetworkIp::Static(ip)) => {
            ensure!(
                !ip.addresses.is_empty(),
                "Static configuration requires an address"
            );
            let mut addresses = Vec::new();
            for entry in &ip.addresses {
                let address = parse_ip(&entry.address, ipv6)?;
                ensure!(
                    entry.prefix <= if ipv6 { 128 } else { 32 },
                    "Invalid prefix length"
                );
                addresses.push(Properties::from([
                    ("address".into(), value(address.to_string())?),
                    ("prefix".into(), value(u32::from(entry.prefix))?),
                ]));
            }
            settings.insert("address-data".into(), value(addresses)?);
            if let Some(gateway) = &ip.gateway {
                settings.insert(
                    "gateway".into(),
                    value(parse_ip(gateway, ipv6)?.to_string())?,
                );
            }
            if let Some(dns) = &ip.dns {
                let dns = if ipv6 {
                    let addresses = dns
                        .iter()
                        .map(|entry| entry.parse::<Ipv6Addr>().map(|ip| ip.octets().to_vec()))
                        .collect::<Result<Vec<_>, _>>()
                        .context("Invalid IPv6 DNS server address")?;
                    value(addresses)?
                } else {
                    let addresses = dns
                        .iter()
                        .map(|entry| {
                            entry
                                .parse::<Ipv4Addr>()
                                .map(|ip| u32::from_ne_bytes(ip.octets()))
                        })
                        .collect::<Result<Vec<_>, _>>()
                        .context("Invalid IPv4 DNS server address")?;
                    value(addresses)?
                };
                settings.insert("dns".into(), dns);
            }
            "manual"
        }
        Some(NetworkIp::Automatic) | None => "auto",
    };
    settings.insert("method".into(), value(method)?);
    Ok(settings)
}

fn parse_ip(text: &str, ipv6: bool) -> anyhow::Result<IpAddr> {
    let address: IpAddr = text.parse().context("Invalid IP address")?;
    ensure!(
        address.is_ipv6() == ipv6,
        "IP address belongs to the other address family"
    );
    Ok(address)
}
