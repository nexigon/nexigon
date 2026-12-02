//! Firewall configurations and the policies that they describe.
//!
//! [`effective_config`] applies `dev.nexigon.firewall.config` to the defaults of
//! the agent configuration. [`Policy::new`] validates a configuration and
//! normalizes its rules for rendering them as nftables rules.

use std::net::IpAddr;
use std::net::Ipv4Addr;
use std::net::Ipv6Addr;

use anyhow::Context;
use anyhow::bail;
use nexigon_api::types::devices::DeviceProperty;
use nexigon_api::types::firewall::FirewallConfig;
use nexigon_api::types::firewall::FirewallProtocol;

use crate::reconcile::hub::check_format;
use crate::reconcile::policy::merge_patch;

/// Apply the configuration property to the defaults of the agent configuration.
///
/// Fails with [`UnsupportedFormat`](crate::reconcile::hub::UnsupportedFormat)
/// if the property has a format version that the agent does not support.
pub(crate) fn effective_config(
    defaults: &FirewallConfig,
    property: Option<&DeviceProperty>,
) -> anyhow::Result<FirewallConfig> {
    let mut config = serde_json::to_value(defaults)?;
    if let Some(property) = property {
        let patch = serde_json::to_value(&property.value)?;
        check_format(&patch)?;
        merge_patch(&mut config, &patch);
    }
    let mut config: FirewallConfig =
        serde_json::from_value(config).context("invalid firewall configuration")?;
    // The effective configuration has the format of this version.
    config.format_version = None;
    Ok(config)
}

/// Validated rules of a firewall configuration, ordered by name.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Policy {
    pub(crate) rules: Vec<Rule>,
}

/// Validated rule allowing incoming connections.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Rule {
    pub(crate) name: String,
    pub(crate) protocol: Option<Protocol>,
    /// Inclusive port ranges; empty for any port.
    pub(crate) ports: Vec<(u16, u16)>,
    /// IPv4 sources; empty for any source unless `sources_v6` is non-empty.
    pub(crate) sources_v4: Vec<Network<Ipv4Addr>>,
    /// IPv6 sources; empty for any source unless `sources_v4` is non-empty.
    pub(crate) sources_v6: Vec<Network<Ipv6Addr>>,
    /// Interface names, which may end with `*`; empty for any interface.
    pub(crate) interfaces: Vec<String>,
}

/// Transport protocol of a rule.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Protocol {
    Tcp,
    Udp,
}

impl Protocol {
    /// Name of the protocol in nftables and firewalld.
    pub(crate) fn name(self) -> &'static str {
        match self {
            Self::Tcp => "tcp",
            Self::Udp => "udp",
        }
    }
}

/// Address or network with its host bits cleared.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Network<A> {
    pub(crate) addr: A,
    /// Prefix length, absent for a single address.
    pub(crate) prefix: Option<u8>,
}

impl Policy {
    /// Validate the rules of a configuration.
    pub(crate) fn new(config: &FirewallConfig) -> anyhow::Result<Self> {
        let mut rules = config
            .rules
            .iter()
            .flatten()
            .map(|(name, rule)| {
                Rule::new(name, rule).with_context(|| format!("invalid firewall rule {name:?}"))
            })
            .collect::<anyhow::Result<Vec<_>>>()?;
        rules.sort_by(|a, b| a.name.cmp(&b.name));
        Ok(Self { rules })
    }
}

impl Rule {
    fn new(name: &str, rule: &nexigon_api::types::firewall::FirewallRule) -> anyhow::Result<Self> {
        let protocol = rule.protocol.as_ref().map(|protocol| match protocol {
            FirewallProtocol::Tcp => Protocol::Tcp,
            FirewallProtocol::Udp => Protocol::Udp,
        });
        let ports = rule
            .ports
            .iter()
            .flatten()
            .map(|range| parse_port_range(&sidex::types::Str::from(range.clone())))
            .collect::<anyhow::Result<Vec<_>>>()?;
        if protocol.is_none() && !ports.is_empty() {
            bail!("ports require a protocol");
        }
        let mut sources_v4 = Vec::new();
        let mut sources_v6 = Vec::new();
        for source in rule.sources.iter().flatten() {
            match parse_network(source)? {
                (IpAddr::V4(addr), prefix) => sources_v4.push(Network { addr, prefix }),
                (IpAddr::V6(addr), prefix) => sources_v6.push(Network { addr, prefix }),
            }
        }
        let interfaces = rule
            .interfaces
            .iter()
            .flatten()
            .map(|interface| validate_interface(interface).map(|()| interface.to_string()))
            .collect::<anyhow::Result<Vec<_>>>()?;
        Ok(Self {
            name: name.to_owned(),
            protocol,
            ports,
            sources_v4,
            sources_v6,
            interfaces,
        })
    }
}

/// Parse a port, such as `22`, or an inclusive range, such as `8000-8100`.
pub(crate) fn parse_port_range(range: &str) -> anyhow::Result<(u16, u16)> {
    let parse = |port: &str| -> anyhow::Result<u16> {
        match port.parse::<u16>() {
            Ok(port) if port > 0 => Ok(port),
            _ => bail!("invalid port {port:?}, expected a number from 1 to 65535"),
        }
    };
    let Some((first, last)) = range.split_once('-') else {
        let port = parse(range)?;
        return Ok((port, port));
    };
    let (first, last) = (parse(first)?, parse(last)?);
    if first > last {
        bail!("invalid port range {range:?}, the first port exceeds the last");
    }
    Ok((first, last))
}

/// Parse an address or a network in CIDR notation and clear its host bits.
fn parse_network(source: &str) -> anyhow::Result<(IpAddr, Option<u8>)> {
    let invalid = || format!("invalid source {source:?}, expected an address or a network");
    let (addr, prefix) = match source.split_once('/') {
        Some((addr, prefix)) => (addr, Some(prefix.parse::<u8>().with_context(invalid)?)),
        None => (source, None),
    };
    let addr = addr.parse::<IpAddr>().with_context(invalid)?;
    let Some(prefix) = prefix else {
        return Ok((addr, None));
    };
    let addr = match addr {
        IpAddr::V4(addr) if prefix <= 32 => {
            let mask = u32::MAX.checked_shl(32 - u32::from(prefix)).unwrap_or(0);
            IpAddr::V4(Ipv4Addr::from_bits(addr.to_bits() & mask))
        }
        IpAddr::V6(addr) if prefix <= 128 => {
            let mask = u128::MAX.checked_shl(128 - u32::from(prefix)).unwrap_or(0);
            IpAddr::V6(Ipv6Addr::from_bits(addr.to_bits() & mask))
        }
        _ => bail!("invalid source {source:?}, the prefix length is too long"),
    };
    Ok((addr, Some(prefix)))
}

/// Check that an interface name is valid, with an optional trailing `*`.
fn validate_interface(interface: &str) -> anyhow::Result<()> {
    // Linux limits interface names to 15 bytes.
    let name = interface.strip_suffix('*').unwrap_or(interface);
    let valid = interface.len() <= 15
        && !interface.is_empty()
        && name
            .bytes()
            .all(|byte| byte.is_ascii_graphic() && !matches!(byte, b'/' | b'*' | b'"' | b'\\'));
    if !valid {
        bail!("invalid interface {interface:?}");
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn config(json: &str) -> FirewallConfig {
        serde_json::from_str(json).unwrap()
    }

    /// Rules are validated and normalized, and invalid rules name the rule.
    #[test]
    fn rules_are_validated() {
        let policy = Policy::new(&config(
            r#"{"rules":{
                "web":{"protocol":"tcp","ports":["443","8000-8100"],"sources":["192.168.1.7/24","fd00::1"],"interfaces":["eth0","br-*"]},
                "lan":{"interfaces":["eth1"]}
            }}"#,
        ))
        .unwrap();
        assert_eq!(policy.rules[0].name, "lan");
        let web = &policy.rules[1];
        assert_eq!(web.ports, [(443, 443), (8000, 8100)]);
        assert_eq!(
            web.sources_v4,
            [Network {
                addr: Ipv4Addr::new(192, 168, 1, 0),
                prefix: Some(24)
            }]
        );
        assert_eq!(web.sources_v6[0].prefix, None);
        assert_eq!(web.interfaces, ["eth0", "br-*"]);

        for (rule, message) in [
            (r#"{"ports":["22"]}"#, "ports require a protocol"),
            (r#"{"protocol":"tcp","ports":["0"]}"#, "invalid port"),
            (
                r#"{"protocol":"tcp","ports":["90-80"]}"#,
                "first port exceeds",
            ),
            (r#"{"sources":["10.0.0.0/33"]}"#, "prefix length"),
            (r#"{"sources":["example.com"]}"#, "invalid source"),
            (r#"{"interfaces":["e*th0"]}"#, "invalid interface"),
            (
                r#"{"interfaces":["averyverylongname"]}"#,
                "invalid interface",
            ),
        ] {
            let error =
                Policy::new(&config(&format!(r#"{{"rules":{{"bad":{rule}}}}}"#))).unwrap_err();
            let error = format!("{error:#}");
            assert!(
                error.contains("\"bad\"") && error.contains(message),
                "{error}"
            );
        }
    }

    /// The property applies to the defaults as a merge patch, so that it can
    /// remove a default rule with `null` and change single fields of a rule.
    #[test]
    fn property_patches_defaults() {
        let defaults = config(
            r#"{"rules":{"ssh":{"protocol":"tcp","ports":["22"]},"mdns":{"protocol":"udp","ports":["5353"]}}}"#,
        );
        let property: DeviceProperty = serde_json::from_str(
            r#"{"name":"dev.nexigon.firewall.config","protected":true,"version":3,"lastUpdated":"2026-01-01T00:00:00Z",
                "value":{"rules":{"ssh":null,"mdns":{"sources":["192.168.0.0/16"]},"web":{"protocol":"tcp","ports":["443"]}}}}"#,
        )
        .unwrap();
        let effective = effective_config(&defaults, Some(&property)).unwrap();
        assert_eq!(
            serde_json::to_value(&effective).unwrap(),
            serde_json::json!({"rules": {
                "mdns": {"protocol": "udp", "ports": ["5353"], "sources": ["192.168.0.0/16"]},
                "web": {"protocol": "tcp", "ports": ["443"]},
            }})
        );
    }
}
