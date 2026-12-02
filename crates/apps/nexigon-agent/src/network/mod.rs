//! Experimental NetworkManager integration.
//!
//! The reconciliation loop reports the device network state and applies
//! protected desired connections through scoped NetworkManager checkpoints.

use std::collections::BTreeMap;
use std::sync::Arc;
use std::sync::atomic::AtomicBool;
use std::sync::atomic::Ordering;
use std::time::Duration;

use anyhow::Context;
use anyhow::ensure;
use jiff::Timestamp;
use nexigon_api::types::devices::DeviceProperty;
use nexigon_api::types::network::NetworkChange;
use nexigon_api::types::network::NetworkChangeState;
use nexigon_api::types::network::NetworkCheckInput;
use nexigon_api::types::network::NetworkConfig;
use nexigon_api::types::network::NetworkScanInput;
use nexigon_api::types::network::NetworkSecrets;
use nexigon_api::types::network::NetworkStatus;
use nexigon_api::types::properties::DeviceCommandDescriptor;
use nexigon_client::ClientBuilder;
use nexigon_ids::ids::DeviceId;
use serde::de::DeserializeOwned;
use serde_json::Value;
use tokio::sync::Mutex;
use tokio::sync::Notify;
use tokio_util::sync::CancellationToken;
use tracing::warn;

use crate::config::Config;
use crate::handlers::CommandRegistry;
use crate::hub_link::HubLink;
use crate::reconcile::hub::FORMAT_VERSION;
use crate::reconcile::hub::Hub;
use crate::reconcile::hub::check_format;
use crate::reconcile::policy::merge_patch;

mod bus;
mod change;
mod observe;
mod probe;
mod profiles;

use bus::NetworkManager;
use change::ROLLBACK_TIMEOUT;
use profiles::OwnedProfile;

pub(crate) const CONFIG: &str = "dev.nexigon.network.config";
const SECRETS: &str = "dev.nexigon.network.secrets";
const STATUS: &str = "dev.nexigon.network.status";
const CHECK: &str = "nexigon.network.check";
const SCAN: &str = "nexigon.network.wifi.scan";
const CHECK_INTERVAL: Duration = Duration::from_secs(60);

/// Configuration shared by the check loop and built-in commands.
pub(crate) struct Network {
    protected: Vec<String>,
    check: Notify,
    retry: AtomicBool,
    device_lock: Arc<Mutex<()>>,
}

impl Network {
    pub(crate) fn enabled(config: &Config, device_lock: Arc<Mutex<()>>) -> Option<Arc<Self>> {
        let config = config.integrations.as_ref()?.network.as_ref()?;
        (config.enabled == Some(true)).then(|| {
            Arc::new(Self {
                protected: config
                    .protected_interfaces
                    .as_ref()
                    .into_iter()
                    .flatten()
                    .map(ToString::to_string)
                    .collect(),
                check: Notify::new(),
                retry: AtomicBool::new(false),
                device_lock,
            })
        })
    }

    pub(crate) fn register(self: &Arc<Self>, registry: &mut CommandRegistry) {
        let network = self.clone();
        registry.register_builtin(
            DeviceCommandDescriptor::new(CHECK)
                .with_description(Some(
                    "Request a network report and configuration check.".into(),
                ))
                .with_category(Some("Network".into()))
                .with_input(Some(
                    serde_json::from_str::<Value>(include_str!(
                        "../../assets/network-check.schema.json"
                    ))
                    .expect("the generated command input schema is JSON")
                    .into(),
                )),
            Arc::new(move |input, _| {
                let network = network.clone();
                Box::pin(async move {
                    let input: Option<NetworkCheckInput> =
                        serde_json::from_value(input).map_err(|error| error.to_string())?;
                    if input.and_then(|input| input.retry).unwrap_or(true) {
                        network.retry.store(true, Ordering::Relaxed);
                    }
                    network.check.notify_one();
                    Ok(None)
                })
            }),
        );
        let network = self.clone();
        registry.register_builtin(
            DeviceCommandDescriptor::new(SCAN)
                .with_description(Some("Scan for Wi-Fi networks on an interface.".into()))
                .with_category(Some("Network".into()))
                .with_input(Some(
                    serde_json::from_str::<Value>(include_str!(
                        "../../assets/network-scan.schema.json"
                    ))
                    .expect("the generated command input schema is JSON")
                    .into(),
                )),
            Arc::new(move |input, _| {
                let network = network.clone();
                Box::pin(async move {
                    let result = async {
                        let input: NetworkScanInput = serde_json::from_value(input)?;
                        ensure!(
                            !network
                                .protected
                                .iter()
                                .any(|name| name == &input.interface),
                            "The agent protects this interface from network changes"
                        );
                        let _lock = network.device_lock.lock().await;
                        let nm = NetworkManager::connect().await?;
                        let result = observe::scan(&nm, &input.interface).await?;
                        Ok(serde_json::to_value(result)?)
                    }
                    .await;
                    result
                        .map(Some)
                        .map_err(|error: anyhow::Error| format!("{error:#}"))
                })
            }),
        );
    }

    pub(crate) async fn run(
        self: Arc<Self>,
        link: HubLink,
        id: DeviceId,
        client: Option<Arc<ClientBuilder>>,
        stopping: CancellationToken,
    ) -> anyhow::Result<()> {
        let mut hub = Hub::new(link.executor(), id);
        let mut report = Report::default();
        let mut force = false;
        loop {
            let session = link.sessions();
            let check =
                self.reconcile_network(&mut hub, &mut report, client.as_deref(), &stopping, force);
            match check.await {
                Ok(()) => {}
                Err(error) => warn!(error = format!("{error:#}"), "network check failed"),
            }
            force = tokio::select! {
                biased;
                () = stopping.cancelled() => return Ok(()),
                () = self.check.notified() => self.retry.swap(false, Ordering::Relaxed),
                () = link.connected_after(session) => false,
                () = tokio::time::sleep(CHECK_INTERVAL) => false,
            };
        }
    }

    #[tracing::instrument(skip_all)]
    async fn reconcile_network(
        &self,
        hub: &mut Hub,
        report: &mut Report,
        client: Option<&ClientBuilder>,
        stopping: &CancellationToken,
        force: bool,
    ) -> anyhow::Result<()> {
        if report.status.is_none()
            && let Some(property) = hub.property(STATUS).await?
        {
            report.status = Some(serde_json::from_value(property.value.into()).context(
                "Could not read the previous network status. Check the device before clearing that property to resume network configuration."
            )?);
        }
        let mut status = NetworkStatus::new(Default::default(), Default::default())
            .with_format_version(Some(FORMAT_VERSION))
            .with_change(
                report
                    .status
                    .as_ref()
                    .and_then(|status| status.change.clone()),
            );
        let nm = match NetworkManager::connect().await {
            Ok(nm) => nm,
            Err(error) => {
                status.last_error = Some(format!("{error:#}").into());
                return report.publish(hub, status).await;
            }
        };
        let Some(actual) = self.observe(&nm, &mut status).await else {
            return report.publish(hub, status).await;
        };
        let properties = async {
            // Older Hubs may return "not found" without supporting this integration.
            hub.require_network_management().await?;
            Ok::<_, anyhow::Error>((hub.property(CONFIG).await?, hub.property(SECRETS).await?))
        };
        let (config, secrets) = match properties.await {
            Ok(properties) => properties,
            Err(error) => {
                status.last_error =
                    Some(format!("Could not read desired network settings: {error:#}").into());
                return report.publish(hub, status).await;
            }
        };
        let config_version = config.as_ref().map(|property| property.version);
        let secrets_version = secrets.as_ref().map(|property| property.version);
        let config_updated_at = config.as_ref().map(|property| property.last_updated);
        let secrets_updated_at = secrets.as_ref().map(|property| property.last_updated);
        let outcome = |state| {
            NetworkChange::new(state)
                .with_config_version(config_version)
                .with_secrets_version(secrets_version)
                .with_config_updated_at(config_updated_at)
                .with_secrets_updated_at(secrets_updated_at)
        };
        if let Some(change) = &status.change
            && change.state == NetworkChangeState::Pending
        {
            if change
                .rollback_at
                .as_ref()
                .is_some_and(|time| *time > Timestamp::now().into())
            {
                return report.publish(hub, status).await;
            }
            status.change = Some(
                change.clone()
                    .with_state(NetworkChangeState::Failed)
                    .with_rollback_at(None)
                    .with_message(Some("The agent stopped before reporting the outcome. Check the current connection before retrying.".into())),
            );
        }
        if !force
            && let Some(change) = &mut status.change
            && change.config_version == config_version
            && change.config_updated_at == config_updated_at
            && matches!(
                change.state,
                NetworkChangeState::Failed | NetworkChangeState::RolledBack
            )
        {
            // Staging or removing an unused credential must not retry a rejected configuration.
            change.secrets_version = secrets_version;
            change.secrets_updated_at = secrets_updated_at;
            return report.publish(hub, status).await;
        }
        let plan = async {
            let config = property_value(config.as_ref(), CONFIG)?;
            check_format(&config).map_err(|error| anyhow::anyhow!(error.config_message()))?;
            let config: NetworkConfig = decode(config, CONFIG)?;
            let desired = config
                .connections
                .unwrap_or_default()
                .into_iter()
                .map(|(id, value)| (id.to_string(), value))
                .collect::<BTreeMap<_, _>>();
            let secrets: NetworkSecrets =
                decode(property_value(secrets.as_ref(), SECRETS)?, SECRETS)?;
            let secrets = secrets
                .wifi
                .unwrap_or_default()
                .into_iter()
                .map(|(id, value)| (id.to_string(), value.into()))
                .collect::<BTreeMap<_, _>>();
            change::prepare(&nm, &self.protected, &desired, &secrets, &actual).await
        };
        match plan.await {
            Ok(plan) if plan.changes.is_empty() => {
                if !plan.unavailable.is_empty() {
                    status.change = Some(
                        outcome(NetworkChangeState::Failed)
                            .with_message(Some(plan.unavailable.join("\n").into())),
                    );
                } else if config_version.is_some() || status.change.is_some() {
                    status.change = Some(outcome(NetworkChangeState::Confirmed));
                }
            }
            Ok(plan) => {
                let Some(client) = client else {
                    status.change = Some(outcome(NetworkChangeState::Failed).with_message(Some(
                        "The agent has no credentials for a separate Hub connection probe.".into(),
                    )));
                    return report.publish(hub, status).await;
                };
                let _lock = self.device_lock.lock().await;
                for change in plan.changes {
                    if stopping.is_cancelled() {
                        return Ok(());
                    }
                    let deadline = Timestamp::now()
                        .checked_add(Duration::from_secs(u64::from(ROLLBACK_TIMEOUT)))?;
                    status.change = Some(
                        outcome(NetworkChangeState::Pending)
                            .with_rollback_at(Some(deadline.into())),
                    );
                    report.publish(hub, status.clone()).await?;
                    let result = change.run(&nm, client, hub.device_id(), stopping).await;
                    if let Err(failure) = result {
                        let state = if failure.rolled_back {
                            NetworkChangeState::RolledBack
                        } else {
                            NetworkChangeState::Failed
                        };
                        status.change = Some(
                            outcome(state)
                                .with_message(Some(format!("{:#}", failure.error).into())),
                        );
                        break;
                    }
                    status.change = Some(outcome(NetworkChangeState::Confirmed));
                    report.dirty = true;
                    report.status = Some(status.clone());
                }
                if !plan.unavailable.is_empty()
                    && status
                        .change
                        .as_ref()
                        .is_some_and(|change| change.state == NetworkChangeState::Confirmed)
                {
                    status.change = Some(
                        outcome(NetworkChangeState::Failed)
                            .with_message(Some(plan.unavailable.join("\n").into())),
                    );
                }
                let _ = self.observe(&nm, &mut status).await;
            }
            Err(error) => {
                status.change = Some(
                    outcome(NetworkChangeState::Failed)
                        .with_message(Some(format!("{error:#}").into())),
                );
            }
        }
        let result = report.publish(hub, status.clone()).await;
        if result.is_err() {
            // Keep the outcome if the live link is still reconnecting after a trial.
            report.status = Some(status);
            report.dirty = true;
        }
        result
    }
    async fn observe(
        &self,
        nm: &NetworkManager,
        status: &mut NetworkStatus,
    ) -> Option<BTreeMap<String, OwnedProfile>> {
        let mut errors = Vec::new();
        let profiles = match profiles::owned(nm).await {
            Ok(profiles) => Some(profiles),
            Err(error) => {
                errors.push(format!("Could not read NetworkManager profiles: {error:#}"));
                None
            }
        };
        let empty = BTreeMap::new();
        let actual = profiles.as_ref().unwrap_or(&empty);
        status.connections = actual
            .iter()
            .map(|(id, profile)| (id.clone().into(), profile.config.clone()))
            .collect();
        let interfaces = observe::interfaces(nm, &self.protected, actual).await;
        let interface_observation_succeeded = interfaces.is_ok();
        match interfaces {
            Ok(observed) => {
                status.connectivity = Some(observed.connectivity);
                status.interfaces = observed.interfaces.into();
                errors.extend(observed.error);
            }
            Err(error) => errors.push(format!("Could not report network interfaces: {error:#}")),
        }
        status.last_error = (!errors.is_empty()).then(|| errors.join("\n").into());
        profiles.filter(|_| interface_observation_succeeded)
    }
}

fn property_value(property: Option<&DeviceProperty>, name: &str) -> anyhow::Result<Value> {
    let mut value = Value::Object(Default::default());
    if let Some(property) = property {
        ensure!(property.protected, "Protect {name} before using it");
        let patch =
            serde_json::to_value(&property.value).context("could not read network property")?;
        ensure!(patch.is_object(), "{name} must be a JSON object");
        merge_patch(&mut value, &patch);
    }
    Ok(value)
}

fn decode<T: DeserializeOwned>(value: Value, name: &str) -> anyhow::Result<T> {
    // Deserialization errors can contain values supplied by the operator.
    serde_json::from_value(value)
        .map_err(|_| anyhow::anyhow!("{name} has invalid network settings"))
}

/// Last published status and any final outcome awaiting reconnection.
#[derive(Default)]
struct Report {
    status: Option<NetworkStatus>,
    dirty: bool,
}

impl Report {
    async fn publish(&mut self, hub: &mut Hub, mut status: NetworkStatus) -> anyhow::Result<()> {
        const REPORT_BUDGET: usize = 56 * 1024;
        if serde_json::to_vec(&status)?.len() > REPORT_BUDGET {
            status.interfaces = status
                .interfaces
                .iter()
                .filter(|interface| {
                    interface.protected
                        || interface.kind
                            != nexigon_api::types::network::NetworkInterfaceKind::Other
                })
                .cloned()
                .collect();
            status.last_error =
                Some("The network report exceeded its size budget. Some data was omitted.".into());
            if serde_json::to_vec(&status)?.len() > REPORT_BUDGET {
                status.interfaces.clear();
                status.connections.clear();
                if let Some(change) = &mut status.change {
                    change.message = change
                        .message
                        .as_ref()
                        .map(|message| crate::reconcile::hub::truncate_event_text(message).into());
                }
            }
        }
        if self.dirty || self.status.as_ref() != Some(&status) {
            hub.set_property(STATUS, &status, None).await?;
            self.status = Some(status);
            self.dirty = false;
        }
        Ok(())
    }
}
