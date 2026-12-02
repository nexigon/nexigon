//! Scoped NetworkManager checkpoint and trial activation for one connection.

use std::collections::BTreeMap;
use std::time::Duration;

use anyhow::Context;
use anyhow::bail;
use anyhow::ensure;
use nexigon_api::types::network::NetworkConnection;
use nexigon_api::types::network::NetworkLink;
use nexigon_api::types::network::NetworkWifiSecurity;
use nexigon_client::ClientBuilder;
use nexigon_ids::ids::DeviceId;
use tokio::time::sleep;
use tokio_util::sync::CancellationToken;
use tracing::warn;
use zbus::OwnedObjectPath;
use zbus::Variant;

use super::bus::ACTIVE;
use super::bus::DEVICE;
use super::bus::IP4;
use super::bus::IP6;
use super::bus::NetworkManager;
use super::bus::Options;
use super::bus::Properties;
use super::bus::Settings;
use super::bus::profile_error;
use super::bus::read_value;
use super::probe;
use super::profiles;
use super::profiles::OwnedProfile;

/// Time before NetworkManager rolls back independently of the agent.
pub(crate) const ROLLBACK_TIMEOUT: u32 = 90;
const TRIAL_TIMEOUT: Duration = Duration::from_secs(60);
const CHECK_INTERVAL: Duration = Duration::from_millis(500);

pub(crate) struct Change<'a> {
    pub(crate) id: String,
    target: Target,
    action: Action<'a>,
}

struct Target {
    interface: String,
    device: OwnedObjectPath,
}

enum Action<'a> {
    Apply {
        settings: Settings,
        previous: Option<&'a OwnedProfile>,
    },
    Prioritize {
        settings: Settings,
        previous: &'a OwnedProfile,
    },
    Forget(&'a OwnedProfile),
}

pub(crate) struct ChangeFailure {
    /// Whether NetworkManager confirmed rollback of an unverified trial.
    pub(crate) rolled_back: bool,
    pub(crate) error: anyhow::Error,
}

struct Trial {
    profile: Option<OwnedObjectPath>,
    timeout_message: String,
}

impl Change<'_> {
    /// Test trial settings before any writes to the persistent profile store.
    #[tracing::instrument(skip_all, fields(profile = %self.id, interface = %self.target.interface))]
    pub(crate) async fn run(
        self,
        nm: &NetworkManager,
        client: &ClientBuilder,
        device_id: &DeviceId,
        stopping: &CancellationToken,
    ) -> Result<(), ChangeFailure> {
        let Self { target, action, .. } = self;
        let checkpoint = async {
            let device = nm.device(&target.interface).await?;
            ensure!(
                device == target.device,
                "The interface changed while preparing the trial"
            );
            target.ensure_standalone(nm).await?;
            nm.checkpoint(&device, ROLLBACK_TIMEOUT).await
        }
        .await
        .map_err(|error| ChangeFailure {
            rolled_back: false,
            error,
        })?;
        let mut trial = Trial {
            profile: None,
            timeout_message: "NetworkManager did not complete the trial in time".into(),
        };
        let result = tokio::select! {
            biased;
            () = stopping.cancelled() => Err(anyhow::anyhow!("the agent stopped during the trial")),
            result = tokio::time::timeout(TRIAL_TIMEOUT, target.test(nm, client, device_id, action, &mut trial)) => {
                result.unwrap_or_else(|_| Err(anyhow::anyhow!(trial.timeout_message)))
            }
        };
        let verified = result.is_ok();
        let result = match result {
            Ok(commit) => commit.run(nm, &checkpoint).await,
            Err(error) => Err(error),
        };
        if let Err(error) = result {
            let (rolled_back, error) = match nm.rollback(&checkpoint, &target.device).await {
                Ok(()) => (true, error),
                Err(rollback) => {
                    warn!(%rollback, "could not confirm NetworkManager checkpoint rollback");
                    (
                        false,
                        error.context(format!(
                            "Could not confirm NetworkManager rollback: {rollback:#}"
                        )),
                    )
                }
            };
            // After confirmation the candidate may already be on disk and the
            // previous profile may be gone. Keep that verified fallback.
            if !verified && let Some(trial) = trial.profile {
                profiles::delete_trial_profile(nm, &trial).await;
            }
            return Err(ChangeFailure {
                rolled_back: rolled_back && !verified,
                error,
            });
        }
        Ok(())
    }
}

impl Target {
    async fn test<'a>(
        &self,
        nm: &NetworkManager,
        client: &ClientBuilder,
        device_id: &DeviceId,
        action: Action<'a>,
        trial: &mut Trial,
    ) -> anyhow::Result<Commit<'a>> {
        let manager = nm.manager().await?;
        match action {
            Action::Apply { settings, previous } => {
                let was_default = match self.active_connection(nm).await? {
                    Some(active) => {
                        self.has_default_route(nm, &nm.proxy(active.as_str(), ACTIVE).await?)
                            .await?
                    }
                    None => false,
                };
                let root = OwnedObjectPath::try_from("/")?;
                let (profile, active, _): (OwnedObjectPath, OwnedObjectPath, Properties) = manager
                    .call(
                        "AddAndActivateConnection2",
                        &(
                            &settings,
                            &self.device,
                            &root,
                            Options::from([("persist", Variant::from("volatile"))]),
                        ),
                    )
                    .await
                    .map_err(|error| {
                        profile_error("NetworkManager refused the trial connection", error)
                    })?;
                trial.profile = Some(profile.clone());
                let connection = nm.proxy(active.as_str(), ACTIVE).await?;
                loop {
                    match connection.get_property::<u32>("State").await? {
                        2 => break,
                        3 | 4 => bail!("NetworkManager could not activate the trial connection"),
                        _ => sleep(CHECK_INTERVAL).await,
                    }
                }
                if was_default || self.has_default_route(nm, &connection).await? {
                    reach_hub(client, device_id, Some(&self.interface), trial).await?;
                }
                reach_hub(client, device_id, None, trial).await?;
                ensure!(
                    connection.get_property::<u32>("State").await? == 2,
                    "The trial connection stopped before confirmation"
                );
                Ok(Commit {
                    save: Some((profile, settings)),
                    delete: previous,
                })
            }
            Action::Prioritize { settings, previous } => {
                reach_hub(client, device_id, None, trial).await?;
                Ok(Commit {
                    save: Some((previous.path.clone(), settings)),
                    delete: None,
                })
            }
            Action::Forget(previous) => {
                if let Some(active) = self.active_profile(nm, &previous.path).await? {
                    manager
                        .call::<_, _, ()>("DeactivateConnection", &(&active,))
                        .await?;
                    while self.active_profile(nm, &previous.path).await?.is_some() {
                        sleep(CHECK_INTERVAL).await;
                    }
                }
                reach_hub(client, device_id, None, trial).await?;
                ensure!(
                    self.active_profile(nm, &previous.path).await?.is_none(),
                    "The previous profile became active during the trial"
                );
                Ok(Commit {
                    save: None,
                    delete: Some(previous),
                })
            }
        }
    }

    async fn ensure_standalone(&self, nm: &NetworkManager) -> anyhow::Result<()> {
        if let Some(active) = self.active_connection(nm).await? {
            let connection = nm.proxy(active.as_str(), ACTIVE).await?;
            // Master is also present on NetworkManager 1.42, before Controller was added.
            let controller: OwnedObjectPath = connection.get_property("Master").await?;
            ensure!(
                controller.as_str() == "/",
                "Interface {} is a port of a NetworkManager controller and cannot be changed independently",
                self.interface
            );
        }
        Ok(())
    }

    async fn active_connection(
        &self,
        nm: &NetworkManager,
    ) -> anyhow::Result<Option<OwnedObjectPath>> {
        let device = nm.proxy(self.device.as_str(), DEVICE).await?;
        let active: OwnedObjectPath = device.get_property("ActiveConnection").await?;
        Ok((active.as_str() != "/").then_some(active))
    }

    async fn active_profile(
        &self,
        nm: &NetworkManager,
        expected: &OwnedObjectPath,
    ) -> anyhow::Result<Option<OwnedObjectPath>> {
        let Some(active) = self.active_connection(nm).await? else {
            return Ok(None);
        };
        let connection = nm.proxy(active.as_str(), ACTIVE).await?;
        let profile: OwnedObjectPath = connection.get_property("Connection").await?;
        Ok((&profile == expected).then_some(active))
    }

    async fn has_default_route(
        &self,
        nm: &NetworkManager,
        connection: &zbus::Proxy<'_>,
    ) -> anyhow::Result<bool> {
        if connection.get_property::<bool>("Default").await?
            || connection.get_property::<bool>("Default6").await?
        {
            return Ok(true);
        }
        // The active connection flags only identify the preferred route.
        let device = nm.proxy(self.device.as_str(), DEVICE).await?;
        for (property, interface) in [("Ip4Config", IP4), ("Ip6Config", IP6)] {
            let path: OwnedObjectPath = device.get_property(property).await?;
            if path.as_str() == "/" {
                continue;
            }
            let ip = nm.proxy(path.as_str(), interface).await?;
            let gateway: String = ip.get_property("Gateway").await?;
            let routes: Vec<Properties> = ip.get_property("RouteData").await?;
            if !gateway.is_empty()
                || routes
                    .iter()
                    .any(|route| read_value::<u32>(route, "prefix") == Some(0))
            {
                return Ok(true);
            }
        }
        Ok(false)
    }
}

struct Commit<'a> {
    save: Option<(OwnedObjectPath, Settings)>,
    delete: Option<&'a OwnedProfile>,
}

impl Commit<'_> {
    async fn run(self, nm: &NetworkManager, checkpoint: &OwnedObjectPath) -> anyhow::Result<()> {
        let manager = nm.manager().await?;
        let active: Vec<OwnedObjectPath> = manager.get_property("Checkpoints").await?;
        ensure!(
            active.contains(checkpoint),
            "The NetworkManager checkpoint expired"
        );
        if let Some((profile, settings)) = self.save {
            profiles::persist(nm, &profile, settings).await?;
        }
        if let Some(previous) = self.delete {
            previous.delete(nm).await?;
        }
        manager
            .call::<_, _, ()>("CheckpointDestroy", &(checkpoint,))
            .await
            .context("could not release the NetworkManager checkpoint")
    }
}

async fn reach_hub(
    client: &ClientBuilder,
    device_id: &DeviceId,
    interface: Option<&str>,
    trial: &mut Trial,
) -> anyhow::Result<()> {
    let path = interface.map_or_else(
        || "the normal route".to_owned(),
        |name| format!("interface {name}"),
    );
    trial.timeout_message = format!("Could not verify access to Nexigon Hub over {path} in time");
    loop {
        let result = tokio::time::timeout(
            Duration::from_secs(12),
            probe::confirm(client, device_id, interface),
        )
        .await;
        match result {
            Ok(Ok(())) => return Ok(()),
            Ok(Err(error)) => {
                tracing::debug!(%error, "trial connection could not reach Nexigon Hub");
                trial.timeout_message = format!(
                    "Could not verify access to Nexigon Hub over {path}: {}",
                    probe::diagnostic(&error)
                );
            }
            Err(error) => {
                tracing::debug!(%error, "Nexigon Hub probe timed out");
                trial.timeout_message = format!(
                    "Could not verify access to Nexigon Hub over {path}: the probe timed out"
                );
            }
        }
        sleep(Duration::from_secs(2)).await;
    }
}

pub(crate) struct Plan<'a> {
    pub(crate) changes: Vec<Change<'a>>,
    pub(crate) unavailable: Vec<String>,
}

pub(crate) async fn prepare<'a>(
    nm: &NetworkManager,
    protected: &[String],
    desired: &BTreeMap<String, NetworkConnection>,
    secrets: &BTreeMap<String, String>,
    previous: &'a BTreeMap<String, OwnedProfile>,
) -> anyhow::Result<Plan<'a>> {
    let mut updates: Vec<_> = desired.iter().collect();
    updates.sort_by_key(|(_, profile)| profile.priority.unwrap_or_default());
    let mut changes = Vec::new();
    let mut unavailable = Vec::new();
    for (id, profile) in updates {
        let before = previous.get(id);
        let secret = match &profile.link {
            NetworkLink::Wifi(wifi) if wifi.security != NetworkWifiSecurity::Open => secrets
                .get(wifi.credential_id.as_deref().unwrap_or(id))
                .map(String::as_str),
            _ => None,
        };
        let settings = profiles::render(id, profile, secret)
            .with_context(|| format!("Invalid connection {id}"))?;
        let mut priority_only = None;
        if let Some(before) = before {
            ensure!(
                before.config.interface == profile.interface,
                "Connection {id} is bound to another interface. Use a new connection ID."
            );
            let mut reprioritized = before.config.clone();
            reprioritized.priority = profile.priority;
            if reprioritized == *profile && before.matching_secret(nm, secret).await? {
                if before.config == *profile {
                    continue;
                }
                priority_only = Some(before);
            }
        }
        let device =
            match change_device(nm, protected, profile.interface.as_str(), &profile.link).await {
                Ok(device) => device,
                Err(error) => {
                    unavailable.push(format!("Connection {id}: {error:#}"));
                    continue;
                }
            };
        changes.push(Change {
            id: id.clone(),
            target: Target {
                interface: profile.interface.to_string(),
                device,
            },
            action: match priority_only {
                Some(previous) => Action::Prioritize { settings, previous },
                None => Action::Apply {
                    settings,
                    previous: before,
                },
            },
        });
    }
    for (id, profile) in previous {
        if desired.contains_key(id) {
            continue;
        }
        let device = match change_device(
            nm,
            protected,
            &profile.config.interface,
            &profile.config.link,
        )
        .await
        {
            Ok(device) => device,
            Err(error) => {
                unavailable.push(format!("Could not forget connection {id}: {error:#}"));
                continue;
            }
        };
        changes.push(Change {
            id: id.clone(),
            target: Target {
                interface: profile.config.interface.to_string(),
                device,
            },
            action: Action::Forget(profile),
        });
    }
    Ok(Plan {
        changes,
        unavailable,
    })
}

async fn change_device(
    nm: &NetworkManager,
    protected: &[String],
    name: &str,
    link: &NetworkLink,
) -> anyhow::Result<OwnedObjectPath> {
    ensure!(
        !protected.iter().any(|protected| protected == name),
        "The agent protects interface {name} from network changes"
    );
    let path = nm.device(name).await?;
    nm.assert_device(&path, profiles::link_type(link)).await?;
    Ok(path)
}
