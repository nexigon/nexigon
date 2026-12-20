//! Collect the system information and enabled agent capabilities reported to Nexigon Hub.

use nexigon_api::types::properties::AgentCommandsConfig;
use nexigon_api::types::properties::AgentConfig;
use nexigon_api::types::properties::AgentInfo;
use nexigon_api::types::properties::AgentTerminalConfig;
use nexigon_api::types::properties::DiskInfo;
use nexigon_api::types::properties::ExportInfo;
use nexigon_api::types::properties::HttpExportInfo;
use nexigon_api::types::properties::MemoryInfo;
use nexigon_api::types::properties::NetworkInterfaceInfo;
use nexigon_api::types::properties::RugixSystemInfo;
use nexigon_api::types::properties::SystemInfo;
use nexigon_api::types::properties::YoctoSystemInfo;
use reportify::ResultExt;

use crate::config::Config;
use crate::config::exports::HttpExport;
use crate::config::exports::checked_exports;

/// Gather available system information for `dev.nexigon.system.info` property.
pub fn get_system_info(config: &Config) -> SystemInfo {
    let mut system = sysinfo::System::new();
    system.refresh_memory();
    let memory = MemoryInfo {
        total: system.total_memory(),
    };
    let networks = sysinfo::Networks::new_with_refreshed_list()
        .iter()
        .map(|(name, network)| NetworkInterfaceInfo {
            name: name.clone().into(),
            mac_address: network.mac_address().to_string().into(),
            ip_addresses: network
                .ip_networks()
                .iter()
                .map(|ip| format!("{}/{}", ip.addr, ip.prefix))
                .map(Into::into)
                .collect(),
        })
        .collect();
    let disks = sysinfo::Disks::new_with_refreshed_list()
        .iter()
        .map(|disk| DiskInfo {
            name: disk.name().to_string_lossy().into_owned().into(),
            filesystem: disk.file_system().to_string_lossy().into_owned().into(),
            mount_point: disk.mount_point().to_string_lossy().into_owned().into(),
            total_space: disk.total_space(),
            available_space: disk.available_space(),
        })
        .collect();
    let exports = config.exports.is_some().then(|| {
        checked_exports(config)
            .iter()
            .flatten()
            .map(export_info)
            .collect::<Vec<_>>()
    });
    SystemInfo {
        name: sysinfo::System::name().map(Into::into),
        version: sysinfo::System::long_os_version().map(Into::into),
        kernel: Some(sysinfo::System::kernel_long_version().into()),
        hostname: sysinfo::System::host_name().map(Into::into),
        arch: Some(sysinfo::System::cpu_arch().into()),
        memory,
        networks,
        disks,
        exports: exports.map(Into::into),
        rugix: get_rugix_info(),
        yocto: get_yocto_info(),
        agent: Some(AgentInfo::new(
            nexigon_version::NEXIGON_GIT_VERSION.to_owned(),
            build_agent_config(config),
        )),
    }
}

/// Information about an export that the agent applies.
///
/// Reports the title also as the deprecated `name`, which earlier versions of
/// Nexigon Hub show.
fn export_info(export: &HttpExport<'_>) -> ExportInfo {
    #[allow(deprecated, reason = "reported for earlier versions of Nexigon Hub")]
    let info = HttpExportInfo {
        id: export.id.map(Into::into),
        title: Some(export.title.into()),
        name: export.title.into(),
        port: export.config.port,
        path: export.path.map(Into::into),
    };
    ExportInfo::Http(info)
}

/// Probe Rugix Ctrl only in builds with system updates or Rugix Apps.
fn get_rugix_info() -> Option<RugixSystemInfo> {
    if !cfg!(any(feature = "system-updates", feature = "rugix-apps")) {
        return None;
    }
    std::process::Command::new("rugix-ctrl")
        .args(["system", "info", "--json"])
        .output()
        .ok()
        .and_then(|output| serde_json::from_slice(&output.stdout).log_error())
        .map(|mut info: RugixSystemInfo| {
            if info.build.is_none() {
                info.build = std::fs::read_to_string("/etc/rugix/system-build-info.json")
                    .ok()
                    .and_then(|build_info| serde_json::from_str(&build_info).log_error());
            }
            info
        })
}

/// Build agent config from the device configuration.
fn build_agent_config(config: &Config) -> AgentConfig {
    let users = terminal_users(config);
    let commands_enabled = config
        .commands
        .as_ref()
        .and_then(|c| c.enabled)
        .unwrap_or(false);
    let agent = AgentConfig::new()
        .with_terminal(Some(
            AgentTerminalConfig::new()
                .with_enabled(Some(users.is_some()))
                .with_users(users.map(|value| value.into_iter().map(Into::into).collect())),
        ))
        .with_commands(Some(
            AgentCommandsConfig::new().with_enabled(Some(commands_enabled)),
        ));
    #[cfg(feature = "docker")]
    let agent = agent.with_docker(Some(crate::docker::agent_config(config)));
    agent
}

/// Collect available terminal users from the config.
fn terminal_users(config: &Config) -> Option<Vec<String>> {
    let (terminal, default_user) = crate::config::enabled_terminal(config)?;
    let mut users = vec![default_user.to_owned()];
    if let Some(allowed) = &terminal.allowed_users {
        for user in allowed {
            if !users.iter().any(|existing| existing == user) {
                users.push(user.clone().into());
            }
        }
    }
    Some(users)
}

/// Read Yocto build information from `/etc/buildinfo` (if available).
fn get_yocto_info() -> Option<YoctoSystemInfo> {
    std::fs::read_to_string("/etc/buildinfo")
        .ok()
        .map(|build_info| YoctoSystemInfo {
            build_info: build_info
                .lines()
                .filter_map(|line| {
                    line.split_once('=')
                        .map(|(key, value)| (key.to_owned(), value.to_owned()))
                })
                .map(|(key, value)| (key.into(), value.into()))
                .collect(),
        })
}
