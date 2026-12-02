//! Types of the Docker Engine API and their conversion into the types of the
//! Docker integration's contract.
//!
//! The types cover the fields that the integration reports. Podman serves the
//! same API, with some fields missing, so most fields are optional.

use std::collections::BTreeMap;
use std::collections::HashMap;

use anyhow::Context;
use jiff::Timestamp;
use nexigon_api::types::docker::DockerContainer;
use nexigon_api::types::docker::DockerContainerDetails;
use nexigon_api::types::docker::DockerContainerNetwork;
use nexigon_api::types::docker::DockerContainerState;
use nexigon_api::types::docker::DockerContainerStats;
use nexigon_api::types::docker::DockerImage;
use nexigon_api::types::docker::DockerMount;
use nexigon_api::types::docker::DockerNetwork;
use nexigon_api::types::docker::DockerPort;
use nexigon_api::types::docker::DockerPortProtocol;
use nexigon_api::types::docker::DockerVolume;
use serde::Deserialize;
use serde::Serialize;
use sidex::types::Seq;
use sidex::types::Str;

/// Label with which Compose records the project of a container, volume, or
/// network.
pub(crate) const COMPOSE_PROJECT_LABEL: &str = "com.docker.compose.project";
/// Label with which Compose records the service of a container.
const COMPOSE_SERVICE_LABEL: &str = "com.docker.compose.service";

/// Response of `GET /version`.
#[derive(Debug, Deserialize)]
#[serde(rename_all = "PascalCase")]
pub(crate) struct Version {
    pub version: String,
    pub api_version: Option<String>,
    pub os: Option<String>,
    pub arch: Option<String>,
    pub kernel_version: Option<String>,
    #[serde(default)]
    pub components: Vec<VersionComponent>,
}

/// Component of the engine in `GET /version`.
#[derive(Debug, Deserialize)]
#[serde(rename_all = "PascalCase")]
pub(crate) struct VersionComponent {
    pub name: String,
}

/// Response of `GET /info`.
#[derive(Debug, Deserialize)]
#[serde(rename_all = "PascalCase")]
pub(crate) struct Info {
    #[serde(default)]
    pub containers: u32,
    #[serde(default)]
    pub containers_running: u32,
    #[serde(default)]
    pub images: u32,
    #[serde(rename = "NCPU")]
    pub ncpu: Option<u32>,
    pub mem_total: Option<u64>,
}

/// Container in `GET /containers/json`.
#[derive(Debug, Deserialize)]
#[serde(rename_all = "PascalCase")]
pub(crate) struct Container {
    pub id: String,
    #[serde(default)]
    pub names: Vec<String>,
    pub image: String,
    #[serde(rename = "ImageID")]
    pub image_id: Option<String>,
    pub command: Option<String>,
    pub created: i64,
    pub state: String,
    pub status: Option<String>,
    #[serde(default)]
    pub ports: Option<Vec<Port>>,
    #[serde(default)]
    pub labels: Option<HashMap<String, String>>,
    #[serde(default)]
    pub mounts: Option<Vec<ContainerMount>>,
}

/// Numbers of containers and running containers of a stack.
#[derive(Debug, Clone, Copy, Default)]
pub(crate) struct StackCounts {
    pub containers: u32,
    pub running: u32,
}

/// Count the containers and running containers of each Compose stack.
pub(crate) fn stack_counts(containers: &[Container]) -> BTreeMap<String, StackCounts> {
    let mut counts = BTreeMap::<String, StackCounts>::new();
    for container in containers {
        if let Some(stack) = container.stack() {
            let entry = counts.entry(stack.to_owned()).or_default();
            entry.containers += 1;
            entry.running += u32::from(container.is_running());
        }
    }
    counts
}

/// Port of a container in `GET /containers/json`.
#[derive(Debug, Deserialize)]
#[serde(rename_all = "PascalCase")]
pub(crate) struct Port {
    #[serde(rename = "IP")]
    pub ip: Option<String>,
    pub private_port: u16,
    pub public_port: Option<u16>,
    #[serde(rename = "Type")]
    pub protocol: String,
}

/// Mount of a container in `GET /containers/json`.
#[derive(Debug, Deserialize)]
#[serde(rename_all = "PascalCase")]
pub(crate) struct ContainerMount {
    pub name: Option<String>,
}

impl Container {
    /// Name of the container without the leading slash.
    pub(crate) fn name(&self) -> &str {
        self.names
            .first()
            .map_or(self.id.as_str(), |name| name.trim_start_matches('/'))
    }

    /// Compose project of the container, if any.
    pub(crate) fn stack(&self) -> Option<&str> {
        label(self.labels.as_ref(), COMPOSE_PROJECT_LABEL)
    }

    /// Compose service of the container, if any.
    pub(crate) fn service(&self) -> Option<&str> {
        label(self.labels.as_ref(), COMPOSE_SERVICE_LABEL)
    }

    pub(crate) fn is_running(&self) -> bool {
        self.state == "running"
    }

    /// Names of the volumes that the container mounts.
    pub(crate) fn volumes(&self) -> impl Iterator<Item = &str> {
        self.mounts
            .iter()
            .flatten()
            .filter_map(|mount| mount.name.as_deref())
    }

    pub(crate) fn into_contract(self) -> anyhow::Result<DockerContainer> {
        let name = self.name().to_owned();
        let stack = self.stack().map(str::to_owned);
        let service = self.service().map(str::to_owned);
        Ok(DockerContainer::new(
            self.id,
            name,
            self.image,
            unix_timestamp(self.created)?.into(),
            container_state(&self.state),
            self.ports
                .unwrap_or_default()
                .into_iter()
                .map(Port::into_contract)
                .collect::<Vec<_>>()
                .into(),
        )
        .with_command(self.command.map(Into::into))
        .with_status(self.status.map(Into::into))
        .with_stack(stack.map(Into::into))
        .with_service(service.map(Into::into)))
    }
}

impl Port {
    fn into_contract(self) -> DockerPort {
        DockerPort::new(self.private_port, port_protocol(&self.protocol))
            .with_public_port(self.public_port)
            .with_ip(self.ip.filter(|ip| !ip.is_empty()).map(Into::into))
    }
}

/// Response of `GET /containers/{id}/json`.
#[derive(Debug, Deserialize)]
#[serde(rename_all = "PascalCase")]
pub(crate) struct ContainerInspect {
    pub id: String,
    pub name: String,
    pub created: String,
    pub image: Option<String>,
    pub state: InspectState,
    pub restart_count: Option<u64>,
    pub config: InspectConfig,
    pub host_config: Option<InspectHostConfig>,
    #[serde(default)]
    pub mounts: Option<Vec<InspectMount>>,
    pub network_settings: Option<InspectNetworkSettings>,
}

/// State of a container in `GET /containers/{id}/json`.
#[derive(Debug, Deserialize)]
#[serde(rename_all = "PascalCase")]
pub(crate) struct InspectState {
    pub status: String,
    pub exit_code: Option<i64>,
    pub error: Option<String>,
    pub started_at: Option<String>,
    pub finished_at: Option<String>,
    pub health: Option<InspectHealth>,
}

/// Health of a container in `GET /containers/{id}/json`.
#[derive(Debug, Deserialize)]
#[serde(rename_all = "PascalCase")]
pub(crate) struct InspectHealth {
    pub status: String,
}

/// Configuration of a container in `GET /containers/{id}/json`.
#[derive(Debug, Deserialize)]
#[serde(rename_all = "PascalCase")]
pub(crate) struct InspectConfig {
    pub image: String,
    #[serde(default)]
    pub env: Option<Vec<String>>,
    #[serde(default)]
    pub cmd: Option<Vec<String>>,
    #[serde(default)]
    pub entrypoint: Option<Vec<String>>,
    pub working_dir: Option<String>,
    pub user: Option<String>,
    #[serde(default)]
    pub labels: Option<HashMap<String, String>>,
    pub tty: Option<bool>,
}

/// Host configuration of a container in `GET /containers/{id}/json`.
#[derive(Debug, Deserialize)]
#[serde(rename_all = "PascalCase")]
pub(crate) struct InspectHostConfig {
    pub privileged: Option<bool>,
    pub network_mode: Option<String>,
    pub restart_policy: Option<InspectRestartPolicy>,
}

/// Restart policy of a container in `GET /containers/{id}/json`.
#[derive(Debug, Deserialize)]
#[serde(rename_all = "PascalCase")]
pub(crate) struct InspectRestartPolicy {
    pub name: Option<String>,
}

/// Mount of a container in `GET /containers/{id}/json`.
#[derive(Debug, Deserialize)]
#[serde(rename_all = "PascalCase")]
pub(crate) struct InspectMount {
    #[serde(rename = "Type")]
    pub kind: Option<String>,
    pub name: Option<String>,
    pub source: Option<String>,
    pub destination: String,
    #[serde(rename = "RW")]
    pub read_write: Option<bool>,
}

/// Network settings of a container in `GET /containers/{id}/json`.
#[derive(Debug, Deserialize)]
#[serde(rename_all = "PascalCase")]
pub(crate) struct InspectNetworkSettings {
    #[serde(default)]
    pub networks: Option<BTreeMap<String, InspectNetwork>>,
    #[serde(default)]
    pub ports: Option<BTreeMap<String, Option<Vec<InspectPortBinding>>>>,
}

/// Network of a container in `GET /containers/{id}/json`.
#[derive(Debug, Deserialize)]
#[serde(rename_all = "PascalCase")]
pub(crate) struct InspectNetwork {
    #[serde(rename = "IPAddress")]
    pub ip_address: Option<String>,
    pub gateway: Option<String>,
    pub mac_address: Option<String>,
}

/// Binding of a port of a container in `GET /containers/{id}/json`.
#[derive(Debug, Deserialize)]
#[serde(rename_all = "PascalCase")]
pub(crate) struct InspectPortBinding {
    pub host_ip: Option<String>,
    pub host_port: Option<String>,
}

impl ContainerInspect {
    /// Whether the restart policy is `always` or `unless-stopped`, so that the
    /// engine restarts the container unless someone stops it.
    pub(crate) fn has_continuous_restart_policy(&self) -> bool {
        let policy = self
            .host_config
            .as_ref()
            .and_then(|config| config.restart_policy.as_ref())
            .and_then(|policy| policy.name.as_deref());
        matches!(policy, Some("always" | "unless-stopped"))
    }

    /// Whether the container has a terminal, which combines its output streams.
    pub(crate) fn has_tty(&self) -> bool {
        self.config.tty.unwrap_or(false)
    }

    /// Convert the details, with the values of environment variables only if
    /// `env_values`.
    pub(crate) fn into_contract(self, env_values: bool) -> anyhow::Result<DockerContainerDetails> {
        let created = rfc3339_timestamp(&self.created).with_context(|| {
            format!(
                "the container engine reported an invalid creation time {:?}",
                self.created
            )
        })?;
        let labels = self.config.labels.unwrap_or_default();
        let stack = labels.get(COMPOSE_PROJECT_LABEL).cloned();
        let service = labels.get(COMPOSE_SERVICE_LABEL).cloned();
        let host_config = self.host_config;
        let network_settings = self.network_settings;
        let ports = network_settings
            .as_ref()
            .and_then(|settings| settings.ports.as_ref())
            .map(inspect_ports)
            .unwrap_or_default();
        let networks = network_settings
            .and_then(|settings| settings.networks)
            .unwrap_or_default()
            .into_iter()
            .map(|(name, network)| {
                DockerContainerNetwork::new(name)
                    .with_ip_address(non_empty(network.ip_address).map(Into::into))
                    .with_gateway(non_empty(network.gateway).map(Into::into))
                    .with_mac_address(non_empty(network.mac_address).map(Into::into))
            })
            .collect::<Vec<_>>();
        let mounts = self
            .mounts
            .unwrap_or_default()
            .into_iter()
            .map(|mount| {
                DockerMount::new(
                    mount.kind.unwrap_or_else(|| "unknown".to_owned()),
                    mount.destination,
                    mount.read_write.unwrap_or(true),
                )
                .with_name(non_empty(mount.name).map(Into::into))
                .with_source(non_empty(mount.source).map(Into::into))
            })
            .collect::<Vec<_>>();
        let restart_policy = host_config
            .as_ref()
            .and_then(|config| config.restart_policy.as_ref())
            .and_then(|policy| non_empty(policy.name.clone()));
        Ok(DockerContainerDetails::new(
            self.id,
            self.name.trim_start_matches('/').to_owned(),
            self.config.image,
            created.into(),
            container_state(&self.state.status),
            strings(
                self.config
                    .env
                    .unwrap_or_default()
                    .into_iter()
                    .map(|variable| match variable.split_once('=') {
                        Some((name, _)) if !env_values => name.to_owned(),
                        _ => variable,
                    })
                    .collect(),
            ),
            labels
                .into_iter()
                .map(|(name, value)| (name.into(), value.into()))
                .collect(),
            mounts.into(),
            networks.into(),
            ports.into(),
        )
        .with_image_id(self.image.map(Into::into))
        .with_started_at(engine_time(self.state.started_at.as_deref()).map(Into::into))
        .with_finished_at(engine_time(self.state.finished_at.as_deref()).map(Into::into))
        .with_exit_code(self.state.exit_code)
        .with_error(non_empty(self.state.error).map(Into::into))
        .with_health(
            self.state
                .health
                .and_then(|health| non_empty(Some(health.status)))
                .map(Into::into),
        )
        .with_restart_count(self.restart_count)
        .with_restart_policy(restart_policy.map(Into::into))
        .with_entrypoint(self.config.entrypoint.map(strings))
        .with_command(self.config.cmd.map(strings))
        .with_working_dir(non_empty(self.config.working_dir).map(Into::into))
        .with_user(non_empty(self.config.user).map(Into::into))
        .with_privileged(host_config.as_ref().and_then(|config| config.privileged))
        .with_network_mode(
            host_config
                .and_then(|config| non_empty(config.network_mode))
                .map(Into::into),
        )
        .with_stack(stack.map(Into::into))
        .with_service(service.map(Into::into)))
    }
}

/// Convert the port map of `GET /containers/{id}/json`, whose keys have the
/// format `<port>/<protocol>`, into ports.
fn inspect_ports(ports: &BTreeMap<String, Option<Vec<InspectPortBinding>>>) -> Vec<DockerPort> {
    let mut result = Vec::new();
    for (key, bindings) in ports {
        let (port, protocol) = key.split_once('/').unwrap_or((key.as_str(), "tcp"));
        let Ok(private_port) = port.parse::<u16>() else {
            continue;
        };
        let protocol = port_protocol(protocol);
        let bindings = bindings.as_deref().unwrap_or_default();
        if bindings.is_empty() {
            result.push(DockerPort::new(private_port, protocol));
            continue;
        }
        for binding in bindings {
            result.push(
                DockerPort::new(private_port, protocol.clone())
                    .with_public_port(
                        binding
                            .host_port
                            .as_deref()
                            .and_then(|port| port.parse().ok()),
                    )
                    .with_ip(non_empty(binding.host_ip.clone()).map(Into::into)),
            );
        }
    }
    result
}

/// Response of `POST /containers/{id}/exec`.
#[derive(Debug, Deserialize)]
#[serde(rename_all = "PascalCase")]
pub(crate) struct ExecCreated {
    pub id: String,
}

/// Request of `POST /containers/{id}/exec`.
#[derive(Debug, Serialize)]
#[serde(rename_all = "PascalCase")]
pub(crate) struct ExecCreate<'a> {
    pub attach_stdin: bool,
    pub attach_stdout: bool,
    pub attach_stderr: bool,
    pub tty: bool,
    pub cmd: &'a [String],
    #[serde(skip_serializing_if = "Option::is_none")]
    pub user: Option<&'a str>,
    pub env: &'a [&'a str],
}

/// Request of `POST /exec/{id}/start`.
#[derive(Debug, Serialize)]
#[serde(rename_all = "PascalCase")]
pub(crate) struct ExecStart {
    pub detach: bool,
    pub tty: bool,
}

/// Response of `GET /exec/{id}/json`.
#[derive(Debug, Deserialize)]
#[serde(rename_all = "PascalCase")]
pub(crate) struct ExecInspect {
    pub running: bool,
    pub exit_code: Option<i32>,
}

/// Sample of `GET /containers/{id}/stats`.
#[derive(Debug, Deserialize)]
pub(crate) struct Stats {
    pub id: Option<String>,
    pub name: Option<String>,
    /// Time of the sample.
    pub read: Option<String>,
    /// Time of the previous sample.
    pub preread: Option<String>,
    #[serde(default)]
    pub cpu_stats: CpuStats,
    #[serde(default)]
    pub precpu_stats: CpuStats,
    #[serde(default)]
    pub memory_stats: MemoryStats,
    #[serde(default)]
    pub networks: Option<HashMap<String, NetworkStats>>,
    #[serde(default)]
    pub blkio_stats: BlkioStats,
    #[serde(default)]
    pub pids_stats: PidsStats,
}

/// CPU usage in a stats sample.
#[derive(Debug, Default, Deserialize)]
pub(crate) struct CpuStats {
    #[serde(default)]
    pub cpu_usage: CpuUsage,
}

/// Total CPU time in a stats sample.
#[derive(Debug, Default, Deserialize)]
pub(crate) struct CpuUsage {
    #[serde(default)]
    pub total_usage: u64,
}

/// Memory usage in a stats sample.
#[derive(Debug, Default, Deserialize)]
pub(crate) struct MemoryStats {
    pub usage: Option<u64>,
    pub limit: Option<u64>,
    #[serde(default)]
    pub stats: Option<HashMap<String, u64>>,
}

/// Network usage of an interface in a stats sample.
#[derive(Debug, Default, Deserialize)]
pub(crate) struct NetworkStats {
    #[serde(default)]
    pub rx_bytes: u64,
    #[serde(default)]
    pub tx_bytes: u64,
}

/// Block I/O in a stats sample.
#[derive(Debug, Default, Deserialize)]
pub(crate) struct BlkioStats {
    #[serde(default)]
    pub io_service_bytes_recursive: Option<Vec<BlkioEntry>>,
}

/// Block I/O of a device in a stats sample.
#[derive(Debug, Default, Deserialize)]
pub(crate) struct BlkioEntry {
    pub op: String,
    pub value: u64,
}

/// Processes in a stats sample.
#[derive(Debug, Default, Deserialize)]
pub(crate) struct PidsStats {
    pub current: Option<u64>,
}

impl Stats {
    /// Convert a sample whose `precpu_stats` holds the previous sample.
    pub(crate) fn into_contract(self, id: &str, name: &str) -> DockerContainerStats {
        let cpu_percent = self.cpu_percent();
        let (network_rx, network_tx) = self
            .networks
            .iter()
            .flat_map(|networks| networks.values())
            .fold((0, 0), |(rx, tx), network| {
                (rx + network.rx_bytes, tx + network.tx_bytes)
            });
        let (block_read, block_write) = self
            .blkio_stats
            .io_service_bytes_recursive
            .iter()
            .flatten()
            .fold((0, 0), |(read, write), entry| {
                match entry.op.to_ascii_lowercase().as_str() {
                    "read" => (read + entry.value, write),
                    "write" => (read, write + entry.value),
                    _ => (read, write),
                }
            });
        DockerContainerStats::new(
            self.id.unwrap_or_else(|| id.to_owned()),
            self.name.map_or_else(
                || name.to_owned(),
                |name| name.trim_start_matches('/').to_owned(),
            ),
            cpu_percent,
            memory_usage(&self.memory_stats),
            network_rx,
            network_tx,
            block_read,
            block_write,
        )
        .with_memory_limit(self.memory_stats.limit)
        .with_pids(self.pids_stats.current)
    }
}

impl Stats {
    /// CPU usage between the previous and this sample in percent of one CPU.
    ///
    /// The usage is the consumed CPU time over the time between the samples.
    /// Podman reports no host-wide CPU time, so unlike `docker stats`, the
    /// computation does not use it.
    fn cpu_percent(&self) -> f64 {
        let (Some(read), Some(preread)) = (
            engine_time(self.read.as_deref()),
            engine_time(self.preread.as_deref()),
        ) else {
            return 0.0;
        };
        let elapsed = read.duration_since(preread).as_secs_f64();
        if elapsed <= 0.0 {
            return 0.0;
        }
        let cpu_delta = self
            .cpu_stats
            .cpu_usage
            .total_usage
            .saturating_sub(self.precpu_stats.cpu_usage.total_usage);
        cpu_delta as f64 / 1e9 / elapsed * 100.0
    }
}

/// Memory usage without the page cache, like `docker stats`.
fn memory_usage(memory: &MemoryStats) -> u64 {
    let usage = memory.usage.unwrap_or(0);
    // cgroup v2 reports the cache as `inactive_file`, cgroup v1 as `total_inactive_file`.
    let cache = memory
        .stats
        .as_ref()
        .and_then(|stats| {
            stats
                .get("inactive_file")
                .or_else(|| stats.get("total_inactive_file"))
        })
        .copied()
        .unwrap_or(0);
    usage.saturating_sub(cache)
}

/// Image in `GET /images/json`.
#[derive(Debug, Deserialize)]
#[serde(rename_all = "PascalCase")]
pub(crate) struct Image {
    pub id: String,
    #[serde(default)]
    pub repo_tags: Option<Vec<String>>,
    #[serde(default)]
    pub repo_digests: Option<Vec<String>>,
    pub created: i64,
    pub size: i64,
}

impl Image {
    pub(crate) fn into_contract(self, containers: Option<u32>) -> anyhow::Result<DockerImage> {
        let tags = self
            .repo_tags
            .unwrap_or_default()
            .into_iter()
            .filter(|tag| tag != "<none>:<none>")
            .collect::<Vec<_>>();
        let digests = self
            .repo_digests
            .unwrap_or_default()
            .into_iter()
            .filter(|digest| digest != "<none>@<none>")
            .collect::<Vec<_>>();
        Ok(DockerImage::new(
            self.id,
            strings(tags),
            strings(digests),
            unix_timestamp(self.created)?.into(),
            u64::try_from(self.size).unwrap_or(0),
        )
        .with_containers(containers))
    }
}

/// Response of `GET /volumes`.
#[derive(Debug, Deserialize)]
#[serde(rename_all = "PascalCase")]
pub(crate) struct Volumes {
    #[serde(default)]
    pub volumes: Option<Vec<Volume>>,
}

/// Volume in `GET /volumes`.
#[derive(Debug, Deserialize)]
#[serde(rename_all = "PascalCase")]
pub(crate) struct Volume {
    pub name: String,
    pub driver: String,
    pub mountpoint: Option<String>,
    pub created_at: Option<String>,
    #[serde(default)]
    pub labels: Option<HashMap<String, String>>,
}

impl Volume {
    pub(crate) fn into_contract(self, containers: Vec<String>) -> DockerVolume {
        let stack = label(self.labels.as_ref(), COMPOSE_PROJECT_LABEL).map(str::to_owned);
        DockerVolume::new(self.name, self.driver, strings(containers))
            .with_mountpoint(non_empty(self.mountpoint).map(Into::into))
            .with_created(engine_time(self.created_at.as_deref()).map(Into::into))
            .with_stack(stack.map(Into::into))
    }
}

/// Network in `GET /networks`.
#[derive(Debug, Deserialize)]
#[serde(rename_all = "PascalCase")]
pub(crate) struct Network {
    pub id: String,
    pub name: String,
    pub driver: String,
    pub scope: Option<String>,
    #[serde(default)]
    pub internal: bool,
    pub created: Option<String>,
    #[serde(rename = "IPAM")]
    pub ipam: Option<Ipam>,
    #[serde(default)]
    pub labels: Option<HashMap<String, String>>,
}

/// Address management of a network in `GET /networks`.
#[derive(Debug, Deserialize)]
#[serde(rename_all = "PascalCase")]
pub(crate) struct Ipam {
    #[serde(default)]
    pub config: Option<Vec<IpamConfig>>,
}

/// Subnet of a network in `GET /networks`.
#[derive(Debug, Deserialize)]
#[serde(rename_all = "PascalCase")]
pub(crate) struct IpamConfig {
    pub subnet: Option<String>,
}

impl Network {
    pub(crate) fn into_contract(self) -> DockerNetwork {
        let stack = label(self.labels.as_ref(), COMPOSE_PROJECT_LABEL).map(str::to_owned);
        let subnets = self
            .ipam
            .and_then(|ipam| ipam.config)
            .unwrap_or_default()
            .into_iter()
            .filter_map(|config| non_empty(config.subnet))
            .collect::<Vec<_>>();
        DockerNetwork::new(
            self.id,
            self.name,
            self.driver,
            self.internal,
            strings(subnets),
        )
        .with_scope(non_empty(self.scope).map(Into::into))
        .with_stack(stack.map(Into::into))
        .with_created(engine_time(self.created.as_deref()).map(Into::into))
    }
}

/// Response of `POST /images/prune`, `POST /volumes/prune`, and
/// `POST /networks/prune`.
#[derive(Debug, Deserialize)]
#[serde(rename_all = "PascalCase")]
pub(crate) struct PruneReport {
    #[serde(default)]
    pub images_deleted: Option<Vec<serde::de::IgnoredAny>>,
    #[serde(default)]
    pub volumes_deleted: Option<Vec<serde::de::IgnoredAny>>,
    #[serde(default)]
    pub networks_deleted: Option<Vec<serde::de::IgnoredAny>>,
    pub space_reclaimed: Option<u64>,
}

impl PruneReport {
    /// Number of removed images, volumes, or networks.
    pub(crate) fn removed(&self) -> usize {
        [
            &self.images_deleted,
            &self.volumes_deleted,
            &self.networks_deleted,
        ]
        .into_iter()
        .flatten()
        .map(Vec::len)
        .sum()
    }
}

/// Request of `POST /volumes/create`.
#[derive(Debug, Serialize)]
#[serde(rename_all = "PascalCase")]
pub(crate) struct VolumeCreate<'a> {
    pub name: &'a str,
    pub driver: &'a str,
}

/// Request of `POST /networks/create`.
#[derive(Debug, Serialize)]
#[serde(rename_all = "PascalCase")]
pub(crate) struct NetworkCreate<'a> {
    pub name: &'a str,
    pub driver: &'a str,
    pub internal: bool,
}

/// Error response of the Engine API.
#[derive(Debug, Deserialize)]
pub(crate) struct ErrorResponse {
    pub message: String,
}

fn label<'a>(labels: Option<&'a HashMap<String, String>>, name: &str) -> Option<&'a str> {
    labels?.get(name).map(String::as_str)
}

/// Map a state reported by the engine, which Podman may capitalize.
fn container_state(state: &str) -> DockerContainerState {
    match state.to_ascii_lowercase().as_str() {
        "created" | "configured" => DockerContainerState::Created,
        "running" => DockerContainerState::Running,
        "paused" => DockerContainerState::Paused,
        "restarting" => DockerContainerState::Restarting,
        "removing" => DockerContainerState::Removing,
        "exited" | "stopped" => DockerContainerState::Exited,
        "dead" => DockerContainerState::Dead,
        _ => DockerContainerState::Other(state.into()),
    }
}

fn port_protocol(protocol: &str) -> DockerPortProtocol {
    match protocol {
        "tcp" => DockerPortProtocol::Tcp,
        "udp" => DockerPortProtocol::Udp,
        "sctp" => DockerPortProtocol::Sctp,
        _ => DockerPortProtocol::Other(protocol.into()),
    }
}

fn unix_timestamp(seconds: i64) -> anyhow::Result<Timestamp> {
    Timestamp::from_second(seconds)
        .with_context(|| format!("the container engine returned an invalid time {seconds}"))
}

fn rfc3339_timestamp(value: &str) -> Option<Timestamp> {
    value.parse().ok()
}

/// Parse a time of the engine, which reports unset times as the zero time of Go.
fn engine_time(value: Option<&str>) -> Option<Timestamp> {
    rfc3339_timestamp(value?).filter(|time| time.as_second() > 0)
}

/// Convert strings into a sequence of the contract.
fn strings(values: Vec<String>) -> Seq<Str> {
    values.into_iter().map(Str::from).collect()
}

fn non_empty(value: Option<String>) -> Option<String> {
    value.filter(|value| !value.is_empty())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// CPU usage is CPU time over the time between samples, and memory usage
    /// excludes the cache.
    #[test]
    fn stats_report_usage() {
        let sample: Stats = serde_json::from_str(
            r#"{
                "id": "abc",
                "name": "/web",
                "read": "2026-01-01T00:00:02Z",
                "preread": "2026-01-01T00:00:00Z",
                "cpu_stats": {"cpu_usage": {"total_usage": 1800000000}},
                "precpu_stats": {"cpu_usage": {"total_usage": 1000000000}},
                "memory_stats": {"usage": 1000, "limit": 4000, "stats": {"inactive_file": 400}},
                "networks": {"eth0": {"rx_bytes": 10, "tx_bytes": 20}, "eth1": {"rx_bytes": 1, "tx_bytes": 2}},
                "blkio_stats": {"io_service_bytes_recursive": [
                    {"op": "Read", "value": 5}, {"op": "write", "value": 7}, {"op": "rios", "value": 100}
                ]},
                "pids_stats": {"current": 3}
            }"#,
        )
        .unwrap();
        let stats = sample.into_contract("abc", "web");
        assert_eq!(&*stats.name, "web");
        assert!((stats.cpu_percent - 40.0).abs() < 1e-9);
        assert_eq!(stats.memory_usage, 600);
        assert_eq!(stats.memory_limit, Some(4000));
        assert_eq!((stats.network_rx, stats.network_tx), (11, 22));
        assert_eq!((stats.block_read, stats.block_write), (5, 7));
        assert_eq!(stats.pids, Some(3));
    }

    /// Ports of an inspected container include each binding and unpublished ports.
    #[test]
    fn inspected_ports_include_bindings() {
        let ports: BTreeMap<String, Option<Vec<InspectPortBinding>>> = serde_json::from_str(
            r#"{
                "80/tcp": [{"HostIp": "0.0.0.0", "HostPort": "8080"}, {"HostIp": "::", "HostPort": "8080"}],
                "53/udp": null
            }"#,
        )
        .unwrap();
        let ports = inspect_ports(&ports);
        assert_eq!(ports.len(), 3);
        assert_eq!(ports[0].private_port, 53);
        assert!(matches!(ports[0].protocol, DockerPortProtocol::Udp));
        assert_eq!(ports[0].public_port, None);
        assert_eq!(ports[1].public_port, Some(8080));
        assert_eq!(ports[2].ip.as_deref(), Some("::"));
    }
}
