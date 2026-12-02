//! The managed firewall in the nftables table `inet nexigon`, and the ruleset
//! of the device.
//!
//! [`Ruleset::render`] translates a [`Policy`] into the commands that replace
//! the table, and [`apply`] runs them in one transaction with `nft`, so that the
//! table never exists partially. The commands use the JSON format of `nft`,
//! which keeps names from the configuration, such as interfaces, from being
//! interpreted as syntax. [`observe`] reads the tables and chains of the
//! device's ruleset and attributes them to the software they belong to.
//!
//! The table has three chains:
//!
//! - `input` filters connections to the device. Its policy drops what no rule accepts.
//! - `forward` sends connections that were redirected to a container, such as to a port
//!   that Docker publishes, to `published`. It accepts other forwarded traffic, which
//!   other tables may still drop.
//! - `published` filters the redirected connections by their original destination port on
//!   the device and drops what no rule accepts.
//!
//! A drop in any table is final, while an accept only ends the processing of
//! its own chain. The table therefore blocks connections regardless of other
//! tables, but other tables, such as those of firewalld, may block connections
//! that it accepts.

use std::path::Path;
use std::process::Stdio;
use std::time::Duration;

use anyhow::Context;
use anyhow::bail;
use nexigon_api::types::firewall::NftablesChain;
use nexigon_api::types::firewall::NftablesStatus;
use nexigon_api::types::firewall::NftablesTable;
use nexigon_api::types::firewall::NftablesTableOwner;
use serde::Deserialize;
use serde::Serialize;
use tokio::io::AsyncWriteExt;
use tokio::process::Command;

use super::policy::Network;
use super::policy::Policy;
use super::policy::Rule;

/// Family of the managed table.
const FAMILY: &str = "inet";
/// Name of the managed table.
pub(crate) const TABLE: &str = "nexigon";
/// Time after which `nft` fails.
const NFT_TIMEOUT: Duration = Duration::from_secs(30);

/// Commands that replace the managed table.
#[derive(Debug, Clone, Serialize)]
pub(crate) struct Ruleset {
    nftables: Vec<NftCommand>,
}

impl Ruleset {
    /// Render the commands that replace the managed table with the policy.
    pub(crate) fn render(policy: &Policy) -> Self {
        let table = || NftObject::Table(NftTable::managed());
        let mut commands = vec![
            // Adding an existing table is no error, so the table can always be
            // deleted, including its chains and rules.
            NftCommand::Add(table()),
            NftCommand::Delete(table()),
            NftCommand::Add(table()),
            NftCommand::Add(NftObject::Chain(NftChain::base("input", "input", "drop"))),
            NftCommand::Add(NftObject::Chain(NftChain::base(
                "forward", "forward", "accept",
            ))),
            NftCommand::Add(NftObject::Chain(NftChain::regular("published"))),
        ];
        let mut rule = |chain: &'static str, expr: Vec<Expr>| {
            commands.push(NftCommand::Add(NftObject::Rule(NftRule::new(chain, expr))));
        };

        rule("input", vec![meta_eq("iif", "lo"), Expr::accept()]);
        rule(
            "input",
            vec![ct_state(&["established", "related"]), Expr::accept()],
        );
        rule("input", vec![ct_state(&["invalid"]), Expr::drop()]);
        rule(
            "input",
            vec![payload_in("icmp", "type", ICMP_TYPES), Expr::accept()],
        );
        rule(
            "input",
            vec![payload_in("icmpv6", "type", ICMPV6_TYPES), Expr::accept()],
        );
        // Replies to DHCP requests, which go to the broadcast address, are no
        // replies to connections of the device.
        rule(
            "input",
            vec![
                payload_eq("udp", "sport", Operand::Number(67)),
                payload_eq("udp", "dport", Operand::Number(68)),
                Expr::accept(),
            ],
        );
        rule(
            "input",
            vec![
                Expr::matches(
                    Operand::payload("ip6", "saddr"),
                    Operand::prefix("fe80::", 10),
                ),
                payload_eq("udp", "sport", Operand::Number(547)),
                payload_eq("udp", "dport", Operand::Number(546)),
                Expr::accept(),
            ],
        );
        for policy_rule in &policy.rules {
            for expr in accept_rules(policy_rule, PortMatch::Destination) {
                rule("input", expr);
            }
        }

        rule(
            "forward",
            vec![ct_state(&["established", "related"]), Expr::accept()],
        );
        rule(
            "forward",
            vec![
                Expr::Match(Match {
                    op: "in",
                    left: Operand::Ct {
                        ct: CtKey {
                            key: "status",
                            dir: None,
                        },
                    },
                    right: Operand::String("dnat".to_owned()),
                }),
                Expr::Jump(Jump {
                    target: "published",
                }),
            ],
        );
        for policy_rule in &policy.rules {
            for expr in accept_rules(policy_rule, PortMatch::OriginalDestination) {
                rule("published", expr);
            }
        }
        rule("published", vec![Expr::drop()]);

        Self { nftables: commands }
    }

    /// Number of rules of each chain of the table, by chain name.
    pub(crate) fn chain_rule_counts(&self) -> Vec<(&'static str, u32)> {
        let mut chains: Vec<(&'static str, u32)> = Vec::new();
        for command in &self.nftables {
            match command {
                NftCommand::Add(NftObject::Chain(chain)) => chains.push((chain.name, 0)),
                NftCommand::Add(NftObject::Rule(rule)) => {
                    let chain = chains
                        .iter_mut()
                        .find(|(name, _)| *name == rule.chain)
                        .expect("rendering adds every chain before its rules");
                    chain.1 += 1;
                }
                _ => {}
            }
        }
        chains
    }
}

/// ICMP messages that the firewall accepts.
const ICMP_TYPES: &[&str] = &[
    "echo-request",
    "destination-unreachable",
    "time-exceeded",
    "parameter-problem",
];

/// ICMPv6 messages that the firewall accepts, which include neighbor discovery
/// and multicast listener discovery.
const ICMPV6_TYPES: &[&str] = &[
    "echo-request",
    "destination-unreachable",
    "packet-too-big",
    "time-exceeded",
    "parameter-problem",
    "nd-router-advert",
    "nd-neighbor-solicit",
    "nd-neighbor-advert",
    "mld-listener-query",
];

/// Replace the managed table according to the rendered commands.
#[tracing::instrument(level = "debug", skip_all)]
pub(crate) async fn apply(ruleset: &Ruleset) -> anyhow::Result<()> {
    let nft = super::find_program("nft").context("nft is not installed")?;
    run_commands(&nft, ruleset)
        .await
        .context("failed to apply the firewall rules")
}

/// Delete the managed table if it exists and nftables is installed.
pub(crate) async fn remove() -> anyhow::Result<()> {
    let Some(nft) = super::find_program("nft") else {
        return Ok(());
    };
    let table = || NftObject::Table(NftTable::managed());
    let commands = Ruleset {
        nftables: vec![NftCommand::Add(table()), NftCommand::Delete(table())],
    };
    run_commands(&nft, &commands)
        .await
        .context("failed to remove the firewall rules")
}

/// Run commands in one transaction of `nft`.
async fn run_commands(nft: &Path, commands: &Ruleset) -> anyhow::Result<()> {
    let input = serde_json::to_vec(commands).context("failed to serialize the ruleset")?;
    run_program(nft, &["-j", "-f", "-"], Some(&input)).await?;
    Ok(())
}

/// Read the tables and chains of the ruleset of the device, or return `None`
/// if nftables is not installed.
#[tracing::instrument(level = "debug")]
pub(crate) async fn observe() -> Option<NftablesStatus> {
    let nft = super::find_program("nft")?;
    let listing = async {
        let output = run_program(&nft, &["-j", "list", "ruleset"], None).await?;
        serde_json::from_slice::<Listing>(&output).context("failed to parse the nftables ruleset")
    };
    Some(match listing.await {
        Ok(listing) => NftablesStatus::new(listing.tables().into()),
        Err(error) => {
            NftablesStatus::new(Vec::new().into()).with_error(Some(format!("{error:#}").into()))
        }
    })
}

/// Read the complete ruleset in the text format of `nft`.
pub(crate) async fn dump() -> anyhow::Result<String> {
    let nft = super::find_program("nft").context("nft is not installed")?;
    let output = run_program(&nft, &["list", "ruleset"], None).await?;
    String::from_utf8(output).context("nft printed invalid UTF-8")
}

/// Run `nft` with optional standard input and return its standard output.
async fn run_program(nft: &Path, args: &[&str], input: Option<&[u8]>) -> anyhow::Result<Vec<u8>> {
    let mut child = Command::new(nft)
        .args(args)
        .stdin(if input.is_some() {
            Stdio::piped()
        } else {
            Stdio::null()
        })
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .context("failed to run nft")?;
    if let Some(input) = input {
        let mut stdin = child.stdin.take().expect("standard input is piped");
        stdin
            .write_all(input)
            .await
            .context("failed to write to nft")?;
    }
    let output = tokio::time::timeout(NFT_TIMEOUT, child.wait_with_output())
        .await
        .map_err(|_| anyhow::anyhow!("nft did not finish within {NFT_TIMEOUT:?}"))?
        .context("failed to run nft")?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        bail!("nft failed ({}): {}", output.status, stderr.trim());
    }
    Ok(output.stdout)
}

/// How a rule matches destination ports.
#[derive(Clone, Copy)]
enum PortMatch {
    /// The destination port of the packet.
    Destination,
    /// The destination port of the connection before it was redirected.
    OriginalDestination,
}

/// Expressions of the nftables rules that accept the connections of a rule.
///
/// Interfaces and address families of the sources each need their own rule.
fn accept_rules(rule: &Rule, ports: PortMatch) -> Vec<Vec<Expr>> {
    let interfaces: Vec<Option<&str>> = if rule.interfaces.is_empty() {
        vec![None]
    } else {
        rule.interfaces
            .iter()
            .map(|name| Some(name.as_str()))
            .collect()
    };
    let source_match = |field: &'static str, networks: Vec<Operand>| {
        (!networks.is_empty())
            .then(|| Expr::matches(Operand::payload(field, "saddr"), Operand::set(networks)))
    };
    let mut sources: Vec<Option<Expr>> = [
        source_match("ip", rule.sources_v4.iter().map(network).collect()),
        source_match("ip6", rule.sources_v6.iter().map(network).collect()),
    ]
    .into_iter()
    .flatten()
    .map(Some)
    .collect();
    if sources.is_empty() {
        sources.push(None);
    }
    let mut rules = Vec::new();
    for interface in &interfaces {
        for source in &sources {
            let mut expr = Vec::new();
            if let Some(interface) = interface {
                expr.push(meta_eq("iifname", interface));
            }
            if let Some(source) = source {
                expr.push(source.clone());
            }
            if let Some(protocol) = rule.protocol {
                expr.push(meta_eq("l4proto", protocol.name()));
                if !rule.ports.is_empty() {
                    let left = match ports {
                        PortMatch::Destination => Operand::payload(protocol.name(), "dport"),
                        PortMatch::OriginalDestination => Operand::Ct {
                            ct: CtKey {
                                key: "proto-dst",
                                dir: Some("original"),
                            },
                        },
                    };
                    let ports = rule
                        .ports
                        .iter()
                        .map(|&(first, last)| {
                            if first == last {
                                Operand::Number(first)
                            } else {
                                Operand::Range {
                                    range: [first, last],
                                }
                            }
                        })
                        .collect();
                    expr.push(Expr::matches(left, Operand::set(ports)));
                }
            }
            expr.push(Expr::accept());
            rules.push(expr);
        }
    }
    rules
}

fn network<A: std::fmt::Display>(network: &Network<A>) -> Operand {
    match network.prefix {
        Some(len) => Operand::Prefix {
            prefix: Prefix {
                addr: network.addr.to_string(),
                len,
            },
        },
        None => Operand::String(network.addr.to_string()),
    }
}

fn meta_eq(key: &'static str, value: &str) -> Expr {
    Expr::matches(
        Operand::Meta {
            meta: MetaKey { key },
        },
        Operand::String(value.to_owned()),
    )
}

fn ct_state(states: &[&str]) -> Expr {
    Expr::Match(Match {
        op: "in",
        left: Operand::Ct {
            ct: CtKey {
                key: "state",
                dir: None,
            },
        },
        right: Operand::List(states.iter().map(|state| (*state).to_owned()).collect()),
    })
}

fn payload_eq(protocol: &'static str, field: &'static str, value: Operand) -> Expr {
    Expr::matches(Operand::payload(protocol, field), value)
}

fn payload_in(protocol: &'static str, field: &'static str, values: &[&str]) -> Expr {
    Expr::matches(
        Operand::payload(protocol, field),
        Operand::set(
            values
                .iter()
                .map(|value| Operand::String((*value).to_owned()))
                .collect(),
        ),
    )
}

/// Command of the JSON format of `nft`.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "lowercase")]
enum NftCommand {
    Add(NftObject),
    Delete(NftObject),
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "lowercase")]
enum NftObject {
    Table(NftTable),
    Chain(NftChain),
    Rule(NftRule),
}

#[derive(Debug, Clone, Serialize)]
struct NftTable {
    family: &'static str,
    name: &'static str,
}

impl NftTable {
    fn managed() -> Self {
        Self {
            family: FAMILY,
            name: TABLE,
        }
    }
}

#[derive(Debug, Clone, Serialize)]
struct NftChain {
    family: &'static str,
    table: &'static str,
    name: &'static str,
    #[serde(rename = "type", skip_serializing_if = "Option::is_none")]
    chain_type: Option<&'static str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    hook: Option<&'static str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    prio: Option<i32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    policy: Option<&'static str>,
}

impl NftChain {
    /// Base chain of the filter type with the default filter priority.
    fn base(name: &'static str, hook: &'static str, policy: &'static str) -> Self {
        Self {
            family: FAMILY,
            table: TABLE,
            name,
            chain_type: Some("filter"),
            hook: Some(hook),
            prio: Some(0),
            policy: Some(policy),
        }
    }

    fn regular(name: &'static str) -> Self {
        Self {
            family: FAMILY,
            table: TABLE,
            name,
            chain_type: None,
            hook: None,
            prio: None,
            policy: None,
        }
    }
}

#[derive(Debug, Clone, Serialize)]
struct NftRule {
    family: &'static str,
    table: &'static str,
    chain: &'static str,
    expr: Vec<Expr>,
}

impl NftRule {
    fn new(chain: &'static str, expr: Vec<Expr>) -> Self {
        Self {
            family: FAMILY,
            table: TABLE,
            chain,
            expr,
        }
    }
}

/// Statement of a rule.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "lowercase")]
enum Expr {
    Match(Match),
    Accept(()),
    Drop(()),
    Jump(Jump),
}

impl Expr {
    fn matches(left: Operand, right: Operand) -> Self {
        Self::Match(Match {
            op: "==",
            left,
            right,
        })
    }

    fn accept() -> Self {
        Self::Accept(())
    }

    fn drop() -> Self {
        Self::Drop(())
    }
}

#[derive(Debug, Clone, Serialize)]
struct Match {
    op: &'static str,
    left: Operand,
    right: Operand,
}

#[derive(Debug, Clone, Serialize)]
struct Jump {
    target: &'static str,
}

/// Operand of a match.
#[derive(Debug, Clone, Serialize)]
#[serde(untagged)]
enum Operand {
    Meta { meta: MetaKey },
    Payload { payload: PayloadField },
    Ct { ct: CtKey },
    Set { set: Vec<Operand> },
    Range { range: [u16; 2] },
    Prefix { prefix: Prefix },
    String(String),
    Number(u16),
    List(Vec<String>),
}

impl Operand {
    fn set(elements: Vec<Operand>) -> Self {
        Self::Set { set: elements }
    }

    fn payload(protocol: &'static str, field: &'static str) -> Self {
        Self::Payload {
            payload: PayloadField { protocol, field },
        }
    }

    fn prefix(addr: &str, len: u8) -> Self {
        Self::Prefix {
            prefix: Prefix {
                addr: addr.to_owned(),
                len,
            },
        }
    }
}

#[derive(Debug, Clone, Serialize)]
struct MetaKey {
    key: &'static str,
}

#[derive(Debug, Clone, Serialize)]
struct PayloadField {
    protocol: &'static str,
    field: &'static str,
}

#[derive(Debug, Clone, Serialize)]
struct CtKey {
    key: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    dir: Option<&'static str>,
}

#[derive(Debug, Clone, Serialize)]
struct Prefix {
    addr: String,
    len: u8,
}

/// Output of `nft -j list ruleset`.
#[derive(Deserialize)]
struct Listing {
    nftables: Vec<ListedObject>,
}

/// Object of a listing, of which only one field is present.
#[derive(Deserialize)]
struct ListedObject {
    table: Option<ListedTable>,
    chain: Option<ListedChain>,
    rule: Option<ListedRule>,
}

#[derive(Deserialize)]
struct ListedTable {
    family: String,
    name: String,
}

#[derive(Deserialize)]
struct ListedChain {
    family: String,
    table: String,
    name: String,
    hook: Option<String>,
    prio: Option<i32>,
    policy: Option<String>,
}

#[derive(Deserialize)]
struct ListedRule {
    family: String,
    table: String,
    chain: String,
}

impl Listing {
    /// Tables of the listing with their chains and the number of their rules.
    fn tables(self) -> Vec<NftablesTable> {
        let mut tables: Vec<NftablesTable> = Vec::new();
        let table_of = |tables: &mut Vec<NftablesTable>, family: &str, name: &str| {
            tables
                .iter()
                .position(|table| *table.family == *family && *table.name == *name)
        };
        for object in self.nftables {
            if let Some(table) = object.table {
                tables.push(NftablesTable::new(
                    table.family,
                    table.name,
                    NftablesTableOwner::Unknown,
                    Vec::new().into(),
                ));
            } else if let Some(chain) = object.chain {
                if let Some(index) = table_of(&mut tables, &chain.family, &chain.table) {
                    tables[index].chains.push(
                        NftablesChain::new(chain.name, 0)
                            .with_hook(chain.hook.map(Into::into))
                            .with_priority(chain.prio)
                            .with_policy(chain.policy.map(Into::into)),
                    );
                }
            } else if let Some(rule) = object.rule
                && let Some(index) = table_of(&mut tables, &rule.family, &rule.table)
                && let Some(chain) = tables[index]
                    .chains
                    .iter_mut()
                    .find(|chain| *chain.name == *rule.chain)
            {
                chain.rules += 1;
            }
        }
        for table in &mut tables {
            table.owner = owner(table);
        }
        tables
    }
}

/// Software that a table most likely belongs to, by the names that it uses.
fn owner(table: &NftablesTable) -> NftablesTableOwner {
    let docker_chains = table
        .chains
        .iter()
        .any(|chain| chain.name.starts_with("DOCKER"));
    match (&*table.family, &*table.name) {
        (FAMILY, TABLE) => NftablesTableOwner::Nexigon,
        (_, "firewalld") => NftablesTableOwner::Firewalld,
        (_, "docker-bridges") => NftablesTableOwner::Docker,
        ("ip" | "ip6", "filter" | "nat" | "mangle" | "raw" | "security") if docker_chains => {
            NftablesTableOwner::Docker
        }
        ("ip" | "ip6", "filter" | "nat" | "mangle" | "raw" | "security") => {
            NftablesTableOwner::Iptables
        }
        _ => NftablesTableOwner::Unknown,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn policy(json: &str) -> Policy {
        Policy::new(&serde_json::from_str(json).unwrap()).unwrap()
    }

    /// A rule with interfaces and sources of both families becomes one nftables
    /// rule per interface and family, matching the destination port for the
    /// device and the original destination port for containers.
    #[test]
    fn rules_are_rendered_per_interface_and_family() {
        let ruleset = Ruleset::render(&policy(
            r#"{"rules":{"web":{"protocol":"tcp","ports":["443","8000-8100"],"sources":["10.0.0.0/8","fd00::/8"],"interfaces":["eth0","wlan*"]}}}"#,
        ));
        let json = serde_json::to_value(&ruleset).unwrap();
        let rules = json["nftables"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|command| command["add"].get("rule"))
            .filter(|rule| {
                rule["expr"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .any(|expr| expr["match"]["left"]["meta"]["key"] == "iifname")
            })
            .collect::<Vec<_>>();
        assert_eq!(rules.len(), 8);
        let input = rules.iter().find(|rule| rule["chain"] == "input").unwrap();
        assert_eq!(
            input["expr"],
            serde_json::from_str::<serde_json::Value>(
                r#"[
                {"match":{"op":"==","left":{"meta":{"key":"iifname"}},"right":"eth0"}},
                {"match":{"op":"==","left":{"payload":{"protocol":"ip","field":"saddr"}},"right":{"set":[{"prefix":{"addr":"10.0.0.0","len":8}}]}}},
                {"match":{"op":"==","left":{"meta":{"key":"l4proto"}},"right":"tcp"}},
                {"match":{"op":"==","left":{"payload":{"protocol":"tcp","field":"dport"}},"right":{"set":[443,{"range":[8000,8100]}]}}},
                {"accept":null}
            ]"#
            )
            .unwrap()
        );
        let published = rules
            .iter()
            .find(|rule| rule["chain"] == "published")
            .unwrap();
        assert_eq!(
            published["expr"][3]["match"]["left"],
            serde_json::from_str::<serde_json::Value>(
                r#"{"ct":{"key":"proto-dst","dir":"original"}}"#
            )
            .unwrap()
        );
        assert_eq!(
            ruleset.chain_rule_counts(),
            [("input", 11), ("forward", 2), ("published", 5)]
        );
    }

    /// Tables are attributed to the software that creates them.
    #[test]
    fn listed_tables_are_attributed() {
        let listing: Listing = serde_json::from_str(
            r#"{"nftables":[
                {"metainfo":{"version":"1.0.6","json_schema_version":1}},
                {"table":{"family":"inet","name":"nexigon","handle":1}},
                {"table":{"family":"inet","name":"firewalld","handle":2}},
                {"table":{"family":"ip","name":"filter","handle":3}},
                {"table":{"family":"ip","name":"nat","handle":4}},
                {"chain":{"family":"inet","table":"nexigon","name":"input","handle":1,"type":"filter","hook":"input","prio":0,"policy":"drop"}},
                {"chain":{"family":"ip","table":"filter","name":"DOCKER-USER","handle":2}},
                {"rule":{"family":"inet","table":"nexigon","chain":"input","handle":3,"expr":[{"accept":null}]}},
                {"rule":{"family":"inet","table":"nexigon","chain":"input","handle":4,"expr":[{"accept":null}]}}
            ]}"#,
        )
        .unwrap();
        let tables = listing.tables();
        let owners = tables
            .iter()
            .map(|table| (table.name.to_string(), table.owner.clone()))
            .collect::<Vec<_>>();
        assert!(matches!(owners[0].1, NftablesTableOwner::Nexigon));
        assert!(matches!(owners[1].1, NftablesTableOwner::Firewalld));
        assert!(matches!(owners[2].1, NftablesTableOwner::Docker));
        assert!(matches!(owners[3].1, NftablesTableOwner::Iptables));
        let input = &tables[0].chains[0];
        assert_eq!(input.rules, 2);
        assert_eq!(input.hook.as_deref(), Some("input"));
        assert_eq!(input.policy.as_deref(), Some("drop"));
    }
}
