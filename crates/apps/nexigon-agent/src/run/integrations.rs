//! Configure integrations once and start their checks after the first identification.
//!
//! Each enabled integration shares its controls with the command registry.
//! The loops use the current session through HubLink and survive reconnects.

use std::path::Path;
use std::sync::Arc;

use nexigon_ids::ids::DeviceId;
use tokio::sync;
use tokio::task::JoinHandle;
use tracing::warn;

use super::ChannelServices;
#[cfg(all(feature = "network", target_os = "linux"))]
use super::Connections;
use super::RunOptions;
use super::Runtime;
#[cfg(all(feature = "system-runtime", target_os = "linux"))]
use super::tasks::TaskKind;
#[cfg(all(feature = "system-runtime", target_os = "linux"))]
use super::tasks::spawn_background;
use crate::config::Config;
#[cfg(feature = "docker")]
use crate::docker::Docker;
#[cfg(feature = "firewall")]
use crate::firewall::FirewallSettings;
use crate::handlers::CommandRegistry;
#[cfg(feature = "rugix-apps")]
use crate::rugix_apps::AppControl;
#[cfg(feature = "rugix-apps")]
use crate::rugix_apps::RugixAppsSettings;
#[cfg(feature = "system-updates")]
use crate::system_updates::SystemUpdates;
#[cfg(feature = "systemd")]
use crate::systemd::SystemdControl;

pub(crate) struct Integrations {
    pub(crate) device_lock: Arc<sync::Mutex<()>>,
    #[cfg(feature = "system-updates")]
    updates: Option<(SystemUpdates, Arc<sync::Notify>)>,
    #[cfg(feature = "rugix-apps")]
    apps: Option<(RugixAppsSettings, AppControl)>,
    #[cfg(feature = "firewall")]
    firewall: Option<(FirewallSettings, Arc<sync::Notify>)>,
    #[cfg(feature = "systemd")]
    systemd: Option<SystemdControl>,
    #[cfg(feature = "docker")]
    docker: Option<Arc<Docker>>,
    #[cfg(all(target_os = "linux", feature = "system-runtime"))]
    runtime: Option<(
        crate::system_runtime::SystemRuntimeSettings,
        Arc<sync::Notify>,
    )>,
    #[cfg(all(target_os = "linux", feature = "network"))]
    network: Option<Arc<crate::network::Network>>,
}

impl Integrations {
    pub(crate) fn new(
        #[allow(unused_variables)] config: &Config,
        #[allow(unused_variables)] config_dir: &Path,
        #[allow(unused_variables)] options: RunOptions,
    ) -> Self {
        #[cfg(feature = "system-updates")]
        let system_updates = options.system_updates.or_else(|| {
            crate::system_updates::settings(config).unwrap_or_else(|error| {
                tracing::error!(
                    error = format!("{error:#}"),
                    "invalid system update integration configuration, system updates are disabled"
                );
                None
            })
        });
        #[cfg(all(target_os = "linux", feature = "system-runtime"))]
        let system_runtime = crate::system_runtime::settings(config)
            .unwrap_or_else(|error| {
                tracing::error!(
                    error = format!("{error:#}"),
                    "invalid System Runtime integration configuration, the integration is disabled"
                );
                None
            })
            .map(|settings| (settings, Arc::new(sync::Notify::new())));
        #[cfg(all(not(target_os = "linux"), feature = "system-runtime"))]
        if config
            .integrations
            .as_ref()
            .and_then(|integrations| integrations.system_runtime.as_ref())
            .is_some_and(|integration| integration.enabled == Some(true))
        {
            warn!("the System Runtime integration is only available on Linux");
        }
        // Serializes changes of the device between the integrations.
        let device_lock = Arc::new(sync::Mutex::new(()));

        Self {
            #[cfg(feature = "system-updates")]
            updates: system_updates.map(|s| (s, Arc::new(sync::Notify::new()))),
            #[cfg(feature = "rugix-apps")]
            apps: crate::rugix_apps::settings(config)
                .map(|s| (s, AppControl::new(device_lock.clone()))),
            #[cfg(feature = "firewall")]
            firewall: crate::firewall::settings(config, config_dir)
                .map(|s| (s, Arc::new(sync::Notify::new()))),
            #[cfg(feature = "systemd")]
            systemd: crate::systemd::settings(config).map(SystemdControl::new),
            #[cfg(feature = "docker")]
            docker: docker_integration(config, config_dir, &device_lock),
            #[cfg(all(target_os = "linux", feature = "system-runtime"))]
            runtime: system_runtime,
            #[cfg(all(target_os = "linux", feature = "network"))]
            network: crate::network::Network::enabled(config, device_lock.clone()),
            device_lock,
        }
    }

    pub(crate) fn channel_services(&self, config: Arc<Config>) -> ChannelServices {
        ChannelServices {
            #[cfg(target_os = "linux")]
            terminal: crate::terminal::TerminalSettings::from_config(&config).map(Arc::new),
            command_registry: self.command_registry(&config).map(Arc::new),
            config,
            #[cfg(feature = "docker")]
            docker: self.docker.clone(),
            #[cfg(feature = "rugix-apps")]
            app_exports: self
                .apps
                .as_ref()
                .filter(|(settings, _)| settings.allow_exports)
                .map(|(_, apps)| apps.exports().clone()),
        }
    }

    fn command_registry(&self, config: &Config) -> Option<CommandRegistry> {
        let mut registry = None;
        if let Some(commands) = config
            .commands
            .as_ref()
            .filter(|commands| commands.enabled == Some(true))
        {
            registry = Some(load_command_registry(
                commands
                    .directory
                    .as_deref()
                    .unwrap_or(Path::new("/etc/nexigon/agent/commands")),
            ));
        }
        #[cfg(feature = "system-updates")]
        if let Some((_, request)) = &self.updates {
            crate::system_updates::register(registry.get_or_insert_default(), request.clone());
        }
        #[cfg(all(target_os = "linux", feature = "system-runtime"))]
        if let Some((_, request)) = &self.runtime {
            crate::system_runtime::register(registry.get_or_insert_default(), request.clone());
        }
        #[cfg(feature = "rugix-apps")]
        if let Some((_, control)) = &self.apps {
            crate::rugix_apps::commands::register(registry.get_or_insert_default(), control);
        }
        #[cfg(feature = "systemd")]
        if let Some(control) = &self.systemd {
            crate::systemd::commands::register(registry.get_or_insert_default(), control);
        }
        #[cfg(feature = "firewall")]
        if let Some((_, request)) = &self.firewall {
            crate::firewall::register(registry.get_or_insert_default(), request.clone());
        }
        #[cfg(feature = "docker")]
        if let Some(docker) = &self.docker {
            crate::docker::commands::register(registry.get_or_insert_default(), docker);
        }
        #[cfg(all(target_os = "linux", feature = "network"))]
        if let Some(network) = &self.network {
            network.register(registry.get_or_insert_default());
        }
        registry
    }

    #[cfg(all(target_os = "linux", feature = "system-runtime"))]
    pub(crate) fn start_agent_record_publisher(
        &self,
        agent_tasks: &mut tokio::task::JoinSet<super::tasks::TaskCompletion>,
        link: &crate::hub_link::HubLink,
        stopping: &tokio_util::sync::CancellationToken,
    ) {
        if let Some((settings, _)) = &self.runtime {
            if settings.agent_records {
                spawn_background(
                    agent_tasks,
                    TaskKind::SystemRuntimeRecords,
                    crate::system_runtime::agent_records::publish(
                        settings.root.clone(),
                        link.clone(),
                        stopping.clone(),
                    ),
                );
            } else {
                crate::system_runtime::agent_records::remove(&settings.root);
            }
        }
    }

    /// Consume the configuration once. Only tasks safe to abort after a grace
    /// period join the supervised group. The caller awaits the others at shutdown.
    pub(crate) fn start(
        self,
        #[allow(unused_variables)] session_device_id: &DeviceId,
        #[allow(unused_variables)] runtime: &mut Runtime,
    ) -> Vec<(&'static str, JoinHandle<anyhow::Result<()>>)> {
        #[allow(unused_mut, reason = "only compiled integrations push tasks")]
        let mut integration_tasks = Vec::new();
        #[cfg(all(target_os = "linux", feature = "network"))]
        let network_probe = match &runtime.connections {
            Connections::Single(_) => None,
            Connections::Reconnecting(reconnector) => Some(reconnector.client()),
        };
        #[cfg(feature = "system-updates")]
        if let Some((settings, check_requested)) = self.updates {
            integration_tasks.push((
                "system update integration",
                tokio::spawn(crate::system_updates::run(
                    settings,
                    runtime.link.clone(),
                    session_device_id.clone(),
                    self.device_lock,
                    check_requested,
                    runtime.stopping.clone(),
                    runtime.shutdown_requested.clone(),
                )),
            ));
        }
        #[cfg(all(target_os = "linux", feature = "system-runtime"))]
        if let Some((settings, refresh)) = self.runtime {
            spawn_background(
                &mut runtime.tasks,
                TaskKind::SystemRuntime,
                crate::system_runtime::run(
                    settings,
                    runtime.link.clone(),
                    session_device_id.clone(),
                    refresh,
                    runtime.stopping.clone(),
                ),
            );
        }
        #[cfg(feature = "rugix-apps")]
        if let Some((settings, app_control)) = self.apps {
            integration_tasks.push((
                "app integration",
                tokio::spawn(crate::rugix_apps::run(
                    settings,
                    runtime.link.clone(),
                    session_device_id.clone(),
                    app_control,
                    runtime.stopping.clone(),
                )),
            ));
        }
        #[cfg(feature = "systemd")]
        if let Some(control) = self.systemd {
            integration_tasks.push((
                "systemd integration",
                tokio::spawn(crate::systemd::run(
                    control,
                    runtime.link.clone(),
                    session_device_id.clone(),
                    runtime.stopping.clone(),
                )),
            ));
        }
        #[cfg(feature = "firewall")]
        if let Some((settings, firewall_check_requested)) = self.firewall {
            integration_tasks.push((
                "firewall integration",
                tokio::spawn(crate::firewall::run(
                    settings,
                    runtime.link.clone(),
                    session_device_id.clone(),
                    firewall_check_requested,
                    runtime.stopping.clone(),
                )),
            ));
        }
        #[cfg(all(target_os = "linux", feature = "network"))]
        if let Some(network) = self.network {
            integration_tasks.push((
                "network integration",
                tokio::spawn(network.run(
                    runtime.link.clone(),
                    session_device_id.clone(),
                    network_probe,
                    runtime.stopping.clone(),
                )),
            ));
        }
        #[cfg(feature = "docker")]
        if let Some(docker) = self.docker
            && docker.settings().stacks_allowed()
        {
            integration_tasks.push((
                "Docker integration",
                tokio::spawn(crate::docker::run(
                    docker,
                    runtime.link.clone(),
                    session_device_id.clone(),
                    runtime.stopping.clone(),
                )),
            ));
        }

        integration_tasks
    }
}

/// A Docker client failure disables only this integration.
#[cfg(feature = "docker")]
fn docker_integration(
    config: &Config,
    config_dir: &Path,
    device_lock: &Arc<sync::Mutex<()>>,
) -> Option<Arc<Docker>> {
    let settings = crate::docker::settings(config, &crate::data_path(config, config_dir))?;
    match Docker::new(settings, device_lock.clone()) {
        Ok(docker) => Some(docker),
        Err(error) => {
            tracing::error!(
                error = format!("{error:#}"),
                "failed to set up the Docker integration, which is disabled"
            );
            None
        }
    }
}

/// Load optional command support without making it an agent startup dependency.
fn load_command_registry(commands_dir: &Path) -> CommandRegistry {
    match CommandRegistry::load_external(commands_dir) {
        Ok(registry) => registry,
        Err(error) => {
            warn!(
                ?commands_dir,
                error = ?error,
                "failed to load command definitions, continuing without external commands"
            );
            CommandRegistry::default()
        }
    }
}

#[cfg(test)]
mod tests {
    use std::path::Path;

    use tempfile::TempDir;

    use super::Integrations;
    use super::load_command_registry;
    use crate::config::Config;

    /// A commands-directory failure leaves an empty registry for agent startup.
    #[test]
    fn command_registry_failures_do_not_escape_startup() {
        let directory = TempDir::new().unwrap();
        let not_a_directory = directory.path().join("commands");
        std::fs::write(&not_a_directory, b"not a directory").unwrap();

        let registry = load_command_registry(&not_a_directory);

        assert!(registry.manifest().commands.is_empty());
    }

    /// Build the same command registry that startup derives from the agent configuration.
    fn command_names(directory: &Path, custom: bool, integrations: &str) -> Option<Vec<String>> {
        let config: Config = toml::from_str(&format!(
            "fingerprint-script = 'unused'\n[commands]\nenabled = {custom}\ndirectory = '{}'\n{integrations}",
            directory.display()
        ))
        .unwrap();
        let registry =
            Integrations::new(&config, directory, Default::default()).command_registry(&config)?;
        Some(
            registry
                .manifest()
                .commands
                .iter()
                .map(|command| command.name.to_string())
                .collect(),
        )
    }

    fn custom_commands_directory() -> TempDir {
        let directory = TempDir::new().unwrap();
        let definition = directory.path().join("custom.toml");
        std::fs::write(
            &definition,
            "[command]\nname = \"custom\"\n\n[exec]\nhandler = [\"./custom.sh\"]\n",
        )
        .unwrap();
        let handler = directory.path().join("custom.sh");
        std::fs::write(&handler, "#!/bin/sh\n").unwrap();
        // The agent skips definitions and handlers that group or others can write.
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&definition, std::fs::Permissions::from_mode(0o600)).unwrap();
            std::fs::set_permissions(&handler, std::fs::Permissions::from_mode(0o700)).unwrap();
        }
        directory
    }

    /// Commands of the Rugix Apps integration in the order of the manifest.
    #[cfg(all(feature = "rugix-apps", any(unix, feature = "system-updates")))]
    const APP_COMMANDS: [&str; 6] = [
        crate::rugix_apps::CHECK_COMMAND,
        "nexigon.rugix-apps.logs",
        "nexigon.rugix-apps.remove",
        "nexigon.rugix-apps.rollback",
        "nexigon.rugix-apps.start",
        "nexigon.rugix-apps.stop",
    ];

    /// Disabling external commands ignores even a valid definition on disk.
    #[test]
    fn disabled_custom_commands_are_not_advertised() {
        let directory = custom_commands_directory();
        assert_eq!(command_names(directory.path(), false, ""), None);
    }

    /// Built-in checks remain available when loading external commands is disabled.
    #[cfg(all(feature = "system-updates", feature = "rugix-apps"))]
    #[test]
    fn integrations_offer_check_commands_without_custom_commands() {
        let directory = custom_commands_directory();
        let integrations = "[integrations.rugix.system-updates]\nenabled = true\n\
                            [integrations.rugix.apps]\nenabled = true";
        let mut expected = vec![crate::system_updates::CHECK_COMMAND];
        expected.extend(APP_COMMANDS);
        assert_eq!(
            command_names(directory.path(), false, integrations).unwrap(),
            expected
        );
    }

    /// Only Unix supports custom commands, whose loading relies on file permissions.
    #[cfg(unix)]
    #[test]
    fn custom_commands_without_integrations() {
        let directory = custom_commands_directory();
        assert_eq!(
            command_names(directory.path(), true, "").unwrap(),
            ["custom"]
        );
    }

    /// The manifest includes the custom command alongside the Rugix Apps commands.
    #[cfg(all(unix, feature = "rugix-apps"))]
    #[test]
    fn custom_commands_extend_app_commands() {
        let directory = custom_commands_directory();
        let integrations = "[integrations.rugix.apps]\nenabled = true";
        let mut expected = vec!["custom"];
        expected.extend(APP_COMMANDS);
        assert_eq!(
            command_names(directory.path(), true, integrations).unwrap(),
            expected
        );
    }
}
