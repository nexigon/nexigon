//! Reading firewalld through its D-Bus API.
//!
//! [`observe`] reads the zones and policies that apply on the device with
//! `busctl`, which prints the replies of firewalld as JSON, so the agent needs
//! no D-Bus implementation of its own. It also finds the rules of the managed
//! firewall that firewalld blocks, as connections must pass both firewalls.

use std::collections::BTreeMap;
use std::collections::BTreeSet;
use std::time::Duration;

use anyhow::Context;
use nexigon_api::types::firewall::FirewalldConflict;
use nexigon_api::types::firewall::FirewalldPolicy;
use nexigon_api::types::firewall::FirewalldService;
use nexigon_api::types::firewall::FirewalldStatus;
use nexigon_api::types::firewall::FirewalldZone;
use serde::Deserialize;
use serde::de::DeserializeOwned;
use sidex::types::Seq;

use super::policy::Policy;
use super::policy::Rule;
use super::policy::parse_port_range;
use crate::reconcile::process;

const DESTINATION: &str = "org.fedoraproject.FirewallD1";
const OBJECT: &str = "/org/fedoraproject/FirewallD1";
const ZONE_INTERFACE: &str = "org.fedoraproject.FirewallD1.zone";
const POLICY_INTERFACE: &str = "org.fedoraproject.FirewallD1.policy";
/// Time after which a request to firewalld fails.
const TIMEOUT: Duration = Duration::from_secs(10);

/// Read firewalld, or return `None` if it is not installed.
///
/// `policy` is the policy of the managed firewall, if any, whose rules are
/// checked against the zones.
#[tracing::instrument(level = "debug", skip_all)]
pub(crate) async fn observe(policy: Option<&Policy>) -> Option<FirewalldStatus> {
    super::find_program("firewalld")?;
    let status = FirewalldStatus::new(false, Seq::new(), Seq::new(), Seq::new());
    if super::find_program("busctl").is_none() {
        return Some(status.with_error(Some("busctl is not installed".into())));
    }
    match read(policy).await {
        Ok(Some(firewalld)) => Some(firewalld),
        // firewalld is not running when its D-Bus name has no owner.
        Ok(None) => Some(status),
        Err(error) => Some(status.with_error(Some(format!("{error:#}").into()))),
    }
}

/// Read the zones and policies of firewalld, or return `None` if it is not
/// running.
async fn read(policy: Option<&Policy>) -> anyhow::Result<Option<FirewalldStatus>> {
    let owned = busctl_reply::<(bool,)>(&[
        "call",
        "org.freedesktop.DBus",
        "/org/freedesktop/DBus",
        "org.freedesktop.DBus",
        "NameHasOwner",
        "s",
        DESTINATION,
    ])
    .await?;
    if !owned.0 {
        return Ok(None);
    }
    let running = get_property::<String>("state").await? == "RUNNING";
    let version = get_property::<String>("version").await?;
    let default_zone =
        call::<String>("org.fedoraproject.FirewallD1", "getDefaultZone", &[]).await?;
    let active_zones = call::<Active>(ZONE_INTERFACE, "getActiveZones", &[]).await?;
    let mut services = Services::default();
    let mut zones = Vec::new();
    let names = active_zones
        .keys()
        .cloned()
        .chain(std::iter::once(default_zone.clone()))
        .collect::<BTreeSet<_>>();
    for name in names {
        let settings =
            call::<ZoneSettings>(ZONE_INTERFACE, "getZoneSettings2", &["s", &name]).await?;
        zones.push(FirewalldZone::new(
            name,
            settings.target.data,
            strings(settings.interfaces),
            strings(settings.sources),
            services.resolve(settings.services).await?,
            format_ports(settings.ports).map(Into::into).collect(),
            strings(settings.rules_str),
        ));
    }
    let mut policies = Vec::new();
    if supports_policies(&version) {
        let active_policies = call::<Active>(POLICY_INTERFACE, "getActivePolicies", &[]).await?;
        for name in active_policies.into_keys() {
            let settings =
                call::<PolicySettings>(POLICY_INTERFACE, "getPolicySettings", &["s", &name])
                    .await?;
            policies.push(FirewalldPolicy::new(
                name,
                settings.target.data,
                strings(settings.ingress_zones),
                strings(settings.egress_zones),
                services.resolve(settings.services).await?,
                format_ports(settings.ports).map(Into::into).collect(),
                strings(settings.rich_rules),
            ));
        }
    }
    let conflicts = policy
        .map(|policy| conflicts(policy, &zones, &default_zone))
        .unwrap_or_default();
    Ok(Some(
        FirewalldStatus::new(running, zones.into(), policies.into(), conflicts.into())
            .with_version(Some(version.into()))
            .with_default_zone(Some(default_zone.into())),
    ))
}

/// Whether firewalld of the version supports policies, which it does since
/// version 0.9.
fn supports_policies(version: &str) -> bool {
    let mut parts = version.split('.').map(|part| part.parse::<u32>().ok());
    match (parts.next().flatten(), parts.next().flatten()) {
        (Some(major), Some(minor)) => (major, minor) >= (0, 9),
        _ => true,
    }
}

/// Find the rules of the managed firewall that firewalld zones block.
///
/// A rule is checked against the zones of its interfaces or, without
/// interfaces, against the zones of all interfaces. Interfaces that no zone
/// lists belong to the default zone. Interface patterns and zones with rich
/// rules are not checked, as the zones that apply or what they allow cannot be
/// determined.
fn conflicts(
    policy: &Policy,
    zones: &[FirewalldZone],
    default_zone: &str,
) -> Vec<FirewalldConflict> {
    let zone_of_interface = |interface: &str| {
        zones
            .iter()
            .find(|zone| zone.interfaces.iter().any(|name| **name == *interface))
            .or_else(|| zones.iter().find(|zone| *zone.name == *default_zone))
    };
    let mut conflicts = Vec::new();
    for rule in &policy.rules {
        let rule_zones: Vec<&FirewalldZone> = if rule.interfaces.is_empty() {
            zones
                .iter()
                .filter(|zone| !zone.interfaces.is_empty() || *zone.name == *default_zone)
                .collect()
        } else {
            // Several interfaces may belong to the same zone.
            let mut rule_zones = Vec::<&FirewalldZone>::new();
            let interface_zones = rule
                .interfaces
                .iter()
                .filter(|interface| !interface.ends_with('*'))
                .filter_map(|interface| zone_of_interface(interface));
            for zone in interface_zones {
                if !rule_zones.iter().any(|known| std::ptr::eq(*known, zone)) {
                    rule_zones.push(zone);
                }
            }
            rule_zones
        };
        for zone in rule_zones {
            if !zone.rich_rules.is_empty() || *zone.target == *"ACCEPT" {
                continue;
            }
            if let Some(ports) = blocked_ports(rule, zone) {
                conflicts.push(FirewalldConflict::new(
                    rule.name.as_str(),
                    zone.name.clone(),
                    ports.into_iter().map(Into::into).collect(),
                ));
            }
        }
    }
    conflicts
}

/// Ports of a rule that a zone does not allow, or `None` if it allows them all.
///
/// A rule for any protocol conflicts without listing ports, as a zone does not
/// allow every protocol unless its target accepts everything, although it may
/// allow some of the connections.
fn blocked_ports(rule: &Rule, zone: &FirewalldZone) -> Option<Vec<String>> {
    let Some(protocol) = rule.protocol else {
        return Some(Vec::new());
    };
    let allowed = zone
        .ports
        .iter()
        .chain(
            zone.services
                .iter()
                .flat_map(|service| service.ports.iter()),
        )
        .filter_map(|port| {
            let (range, port_protocol) = port.split_once('/')?;
            (port_protocol == protocol.name()).then_some(range)?;
            parse_port_range(range).ok()
        })
        .collect::<Vec<_>>();
    let requested = if rule.ports.is_empty() {
        vec![(1, u16::MAX)]
    } else {
        rule.ports.clone()
    };
    let blocked = requested
        .into_iter()
        .flat_map(|range| subtract(range, &allowed))
        .map(|(first, last)| {
            if first == last {
                format!("{first}/{}", protocol.name())
            } else {
                format!("{first}-{last}/{}", protocol.name())
            }
        })
        .collect::<Vec<_>>();
    (!blocked.is_empty()).then_some(blocked)
}

/// Subtract the allowed ranges from an inclusive range.
fn subtract(range: (u16, u16), allowed: &[(u16, u16)]) -> Vec<(u16, u16)> {
    let mut remaining = vec![range];
    for &(first, last) in allowed {
        remaining = remaining
            .into_iter()
            .flat_map(|(start, end)| {
                let mut parts = Vec::new();
                if last < start || first > end {
                    parts.push((start, end));
                } else {
                    if first > start {
                        parts.push((start, first - 1));
                    }
                    if last < end {
                        parts.push((last + 1, end));
                    }
                }
                parts
            })
            .collect();
    }
    remaining
}

/// Services by name, with their ports resolved once per observation.
#[derive(Default)]
struct Services {
    ports: BTreeMap<String, Vec<String>>,
}

impl Services {
    /// Resolve the ports of the services, including the services they include.
    async fn resolve(
        &mut self,
        names: Option<Variant<Vec<String>>>,
    ) -> anyhow::Result<Seq<FirewalldService>> {
        let mut services = Vec::new();
        for name in names.map(|names| names.data).unwrap_or_default() {
            let ports = self.ports(&name).await?;
            services.push(FirewalldService::new(
                name,
                ports.into_iter().map(Into::into).collect(),
            ));
        }
        Ok(services.into())
    }

    async fn ports(&mut self, name: &str) -> anyhow::Result<Vec<String>> {
        let mut ports = Vec::new();
        let mut pending = vec![name.to_owned()];
        let mut seen = BTreeSet::new();
        while let Some(name) = pending.pop() {
            if !seen.insert(name.clone()) {
                continue;
            }
            if let Some(known) = self.ports.get(&name) {
                ports.extend(known.iter().cloned());
                continue;
            }
            let settings = call::<ServiceSettings>(
                "org.fedoraproject.FirewallD1",
                "getServiceSettings2",
                &["s", &name],
            )
            .await?;
            let own = format_ports(settings.ports).collect::<Vec<_>>();
            ports.extend(own.iter().cloned());
            pending.extend(
                settings
                    .includes
                    .map(|names| names.data)
                    .unwrap_or_default(),
            );
            self.ports.insert(name, own);
        }
        Ok(ports)
    }
}

/// Call a method of firewalld and return its single result.
async fn call<T: DeserializeOwned>(
    interface: &str,
    method: &str,
    args: &[&str],
) -> anyhow::Result<T> {
    let mut command = vec!["call", DESTINATION, OBJECT, interface, method];
    command.extend_from_slice(args);
    let reply = busctl_reply::<(T,)>(&command)
        .await
        .with_context(|| format!("failed to call {method} of firewalld"))?;
    Ok(reply.0)
}

/// Read a property of firewalld.
async fn get_property<T: DeserializeOwned>(name: &str) -> anyhow::Result<T> {
    busctl_reply(&["get-property", DESTINATION, OBJECT, DESTINATION, name])
        .await
        .with_context(|| format!("failed to read the firewalld property {name}"))
}

/// Run `busctl` and decode its reply.
///
/// Calls do not start firewalld when it is stopped.
async fn busctl_reply<T: DeserializeOwned>(args: &[&str]) -> anyhow::Result<T> {
    let args = [&["--json=short", "--auto-start=no"], args].concat();
    let output = tokio::time::timeout(TIMEOUT, process::run("busctl", &args))
        .await
        .map_err(|_| anyhow::anyhow!("busctl did not finish within {TIMEOUT:?}"))??;
    let reply: Reply<T> = serde_json::from_str(&output).context("failed to parse the reply")?;
    Ok(reply.data)
}

fn strings(values: Option<Variant<Vec<String>>>) -> Seq<sidex::types::Str> {
    values
        .map(|values| values.data)
        .unwrap_or_default()
        .into_iter()
        .map(Into::into)
        .collect()
}

/// Ports in the format of the status, such as `22/tcp`.
fn format_ports(values: Option<Variant<Vec<(String, String)>>>) -> impl Iterator<Item = String> {
    values
        .map(|values| values.data)
        .unwrap_or_default()
        .into_iter()
        .map(|(port, protocol)| format!("{port}/{protocol}"))
}

/// Active zones or policies with their interfaces and sources, or zones.
type Active = BTreeMap<String, BTreeMap<String, Vec<String>>>;

/// Reply of `busctl --json=short`.
#[derive(Deserialize)]
struct Reply<T> {
    data: T,
}

/// Value of a D-Bus variant.
#[derive(Deserialize)]
struct Variant<T> {
    data: T,
}

/// Settings of a zone from `getZoneSettings2`.
#[derive(Deserialize)]
struct ZoneSettings {
    target: Variant<String>,
    services: Option<Variant<Vec<String>>>,
    ports: Option<Variant<Vec<(String, String)>>>,
    interfaces: Option<Variant<Vec<String>>>,
    sources: Option<Variant<Vec<String>>>,
    rules_str: Option<Variant<Vec<String>>>,
}

/// Settings of a policy from `getPolicySettings`.
#[derive(Deserialize)]
struct PolicySettings {
    target: Variant<String>,
    services: Option<Variant<Vec<String>>>,
    ports: Option<Variant<Vec<(String, String)>>>,
    rich_rules: Option<Variant<Vec<String>>>,
    ingress_zones: Option<Variant<Vec<String>>>,
    egress_zones: Option<Variant<Vec<String>>>,
}

/// Settings of a service from `getServiceSettings2`.
#[derive(Deserialize)]
struct ServiceSettings {
    ports: Option<Variant<Vec<(String, String)>>>,
    includes: Option<Variant<Vec<String>>>,
}

#[cfg(test)]
mod tests {
    use super::*;

    fn zone(
        name: &str,
        interfaces: &[&str],
        ports: &[&str],
        services: &[(&str, &[&str])],
    ) -> FirewalldZone {
        FirewalldZone::new(
            name,
            "default",
            interfaces
                .iter()
                .map(|&name| name.into())
                .collect::<Vec<_>>()
                .into(),
            Vec::new().into(),
            services
                .iter()
                .map(|(name, ports)| {
                    FirewalldService::new(
                        *name,
                        ports
                            .iter()
                            .map(|&port| port.into())
                            .collect::<Vec<_>>()
                            .into(),
                    )
                })
                .collect::<Vec<_>>()
                .into(),
            ports
                .iter()
                .map(|&port| port.into())
                .collect::<Vec<_>>()
                .into(),
            Vec::new().into(),
        )
    }

    /// Rules are checked against the zones of their interfaces, and only the
    /// ports that a zone does not allow through its ports or services are
    /// reported.
    #[test]
    fn conflicts_name_the_blocked_ports() {
        let policy = Policy::new(
            &serde_json::from_str(
                r#"{"rules":{
                    "ssh":{"protocol":"tcp","ports":["22"]},
                    "web":{"protocol":"tcp","ports":["80","8000-8100"],"interfaces":["eth1"]},
                    "containers":{"interfaces":["docker0"]},
                    "pattern":{"protocol":"udp","interfaces":["wlan*"]}
                }}"#,
            )
            .unwrap(),
        )
        .unwrap();
        let mut docker = zone("docker", &["docker0"], &[], &[]);
        docker.target = "ACCEPT".into();
        let zones = [
            zone("public", &["eth0"], &["8050/tcp"], &[("ssh", &["22/tcp"])]),
            zone("internal", &["eth1"], &["8000-8049/tcp"], &[]),
            docker,
        ];
        let conflicts = conflicts(&policy, &zones, "public")
            .into_iter()
            .map(|conflict| {
                (
                    conflict.rule.to_string(),
                    conflict.zone.to_string(),
                    conflict
                        .ports
                        .iter()
                        .map(ToString::to_string)
                        .collect::<Vec<_>>(),
                )
            })
            .collect::<Vec<_>>();
        assert_eq!(
            conflicts,
            [
                (
                    "ssh".to_owned(),
                    "internal".to_owned(),
                    vec!["22/tcp".to_owned()]
                ),
                (
                    "web".to_owned(),
                    "internal".to_owned(),
                    vec!["80/tcp".to_owned(), "8050-8100/tcp".to_owned()]
                ),
            ]
        );
    }
}
