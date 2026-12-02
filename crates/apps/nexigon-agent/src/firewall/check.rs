//! Checks of the firewall integration.
//!
//! A check reads `dev.nexigon.firewall.config`, applies it to the managed
//! firewall if it changed, and publishes the firewalls of the device in
//! `dev.nexigon.firewall.status` if they changed. A refresh, which follows
//! changes of the ruleset, restores the managed table if it is missing or its
//! chains no longer have the rendered number of rules, and publishes the
//! changes.

use nexigon_api::types::devices::DeviceProperty;
use nexigon_api::types::firewall::FirewallConfig;
use nexigon_api::types::firewall::FirewallManagedStatus;
use nexigon_api::types::firewall::FirewallRulesOrigin;
use nexigon_api::types::firewall::FirewallStatus;
use nexigon_api::types::firewall::NftablesStatus;
use nexigon_api::types::firewall::NftablesTableOwner;
use nexigon_ids::ids::DeviceId;
use tracing::info;
use tracing::warn;

use super::FirewallSettings;
use super::nftables;
use super::nftables::Ruleset;
use super::policy::Policy;
use super::policy::effective_config;
use super::state;
use crate::config::firewall::FirewallState;
use crate::hub_link::HubExecutor;
use crate::reconcile::hub::Hub;

/// Device property holding the desired state of the managed firewall.
pub(crate) const CONFIG_PROPERTY: &str = "dev.nexigon.firewall.config";
/// Device property holding the firewalls of the device.
pub(crate) const STATUS_PROPERTY: &str = "dev.nexigon.firewall.status";

/// Firewall integration, which owns the managed table while it runs.
pub(crate) struct Checker {
    settings: FirewallSettings,
    hub: Hub,
    managed: Option<Managed>,
    /// Status that was published last.
    published: Option<String>,
}

struct Managed {
    origin: FirewallRulesOrigin,
    /// Effective configuration, which the firewall applies unless `applied`
    /// is absent.
    config: FirewallConfig,
    config_version: Option<u64>,
    /// Policy and ruleset of `config`, absent if applying it failed.
    applied: Option<Applied>,
    /// Whether saving `config` as the state failed.
    unsaved: bool,
    /// Why the last configuration, or saving it, failed.
    last_error: Option<String>,
    /// Why restoring the table after another program changed it failed.
    repair_error: Option<String>,
}

struct Applied {
    policy: Policy,
    ruleset: Ruleset,
}

impl Checker {
    /// Create the integration and apply the configuration that applied last.
    pub(crate) async fn start(
        settings: FirewallSettings,
        executor: HubExecutor,
        device_id: DeviceId,
    ) -> Self {
        let managed = if settings.manage {
            Some(Managed::restore(&settings).await)
        } else {
            // The kernel keeps the table of an earlier run that managed the
            // firewall until a reboot.
            if let Err(error) = nftables::remove().await {
                warn!(
                    error = format!("{error:#}"),
                    "failed to remove the firewall table"
                );
            }
            None
        };
        Self {
            settings,
            hub: Hub::new(executor, device_id),
            managed,
            published: None,
        }
    }

    /// Apply the device's configuration and publish the status.
    ///
    /// Fails if Nexigon Hub is unreachable.
    pub(crate) async fn check(&mut self) -> anyhow::Result<()> {
        let property = self.hub.property(CONFIG_PROPERTY).await?;
        if let Some(managed) = &mut self.managed {
            managed.configure(&self.settings, property.as_ref()).await;
        }
        self.publish().await
    }

    /// Restore the managed table if it is missing or its chains differ from the
    /// rendered ruleset in name or number of rules, and publish the status if
    /// it changed.
    pub(crate) async fn refresh(&mut self) -> anyhow::Result<()> {
        self.publish().await
    }

    /// Observe the firewalls and publish them if they changed.
    async fn publish(&mut self) -> anyhow::Result<()> {
        let mut nftables = nftables::observe().await;
        if let (Some(managed), Some(observed)) = (&mut self.managed, &nftables)
            && managed.repair(observed).await
        {
            nftables = nftables::observe().await;
        }
        let policy = self
            .managed
            .as_ref()
            .and_then(|managed| managed.applied.as_ref())
            .map(|applied| &applied.policy);
        let status = FirewallStatus::new()
            .with_managed(self.managed.as_ref().map(Managed::status))
            .with_nftables(nftables)
            .with_firewalld(super::firewalld::observe(policy).await);
        let serialized = serde_json::to_string(&status)?;
        if self.published.as_ref() == Some(&serialized) {
            return Ok(());
        }
        self.hub
            .set_property(STATUS_PROPERTY, &status, None)
            .await?;
        self.published = Some(serialized);
        Ok(())
    }
}

impl Managed {
    /// Apply the configuration that applied last, or the initial rules.
    ///
    /// If the saved configuration cannot be read, this applies no rules until
    /// the first check applies the device's configuration.
    async fn restore(settings: &FirewallSettings) -> Self {
        let mut last_error = None;
        let (origin, config, config_version) = match state::load(&settings.data_path).await {
            Ok(Some(state)) => (
                FirewallRulesOrigin::Configured,
                state.config,
                state.config_version,
            ),
            Ok(None) => (FirewallRulesOrigin::Initial, settings.initial.clone(), None),
            Err(error) => {
                warn!(
                    error = format!("{error:#}"),
                    "blocking incoming connections until the first check"
                );
                last_error = Some(format!("{error:#}"));
                (FirewallRulesOrigin::Initial, FirewallConfig::new(), None)
            }
        };
        let mut managed = Self {
            origin,
            config,
            config_version,
            applied: None,
            unsaved: false,
            last_error,
            repair_error: None,
        };
        let config = managed.config.clone();
        if let Err(error) = managed.apply(&config).await {
            managed.last_error = Some(match managed.last_error.take() {
                Some(cause) => format!("{cause}; {error:#}"),
                None => format!("{error:#}"),
            });
        }
        managed
    }

    /// Apply the effective configuration of the property, if it changed.
    async fn configure(&mut self, settings: &FirewallSettings, property: Option<&DeviceProperty>) {
        let config_version = property.map(|property| property.version);
        let config = match effective_config(&settings.defaults, property) {
            Ok(config) => config,
            Err(error) => {
                warn!(
                    error = format!("{error:#}"),
                    "invalid firewall configuration"
                );
                self.last_error = Some(format!("{error:#}"));
                return;
            }
        };
        let unchanged = matches!(self.origin, FirewallRulesOrigin::Configured)
            && self.applied.is_some()
            && self.config == config;
        if unchanged {
            self.config_version = config_version;
            self.last_error = None;
            if self.unsaved {
                self.save(settings).await;
            }
            return;
        }
        match self.apply(&config).await {
            Ok(()) => {
                info!(?config_version, "applied the firewall configuration");
                self.origin = FirewallRulesOrigin::Configured;
                self.config = config;
                self.config_version = config_version;
                self.last_error = None;
                self.save(settings).await;
            }
            Err(error) => {
                warn!(
                    error = format!("{error:#}"),
                    "failed to apply the firewall configuration"
                );
                self.last_error = Some(format!("{error:#}"));
            }
        }
    }

    /// Save the configuration, so that it also applies after a reboot.
    async fn save(&mut self, settings: &FirewallSettings) {
        let state =
            FirewallState::new(self.config.clone()).with_config_version(self.config_version);
        match state::save(&settings.data_path, &state).await {
            Ok(()) => self.unsaved = false,
            Err(error) => {
                warn!(
                    error = format!("{error:#}"),
                    "failed to save the firewall state"
                );
                self.unsaved = true;
                self.last_error = Some(format!(
                    "the rules apply, but not after a reboot: {error:#}"
                ));
            }
        }
    }

    async fn apply(&mut self, config: &FirewallConfig) -> anyhow::Result<()> {
        let policy = Policy::new(config)?;
        let ruleset = Ruleset::render(&policy);
        nftables::apply(&ruleset).await?;
        self.applied = Some(Applied { policy, ruleset });
        self.repair_error = None;
        Ok(())
    }

    /// Apply the ruleset again if the observed table is missing or its chains
    /// differ in their number of rules, and return whether it tried.
    async fn repair(&mut self, observed: &NftablesStatus) -> bool {
        let Some(Applied { ruleset, .. }) = &self.applied else {
            return false;
        };
        if observed.error.is_some() {
            return false;
        }
        let table = observed
            .tables
            .iter()
            .find(|table| matches!(table.owner, NftablesTableOwner::Nexigon));
        let chains = table.map(|table| {
            table
                .chains
                .iter()
                .map(|chain| (chain.name.to_string(), chain.rules))
                .collect::<Vec<_>>()
        });
        let expected = ruleset
            .chain_rule_counts()
            .into_iter()
            .map(|(name, rules)| (name.to_owned(), rules))
            .collect::<Vec<_>>();
        if chains.as_ref() == Some(&expected) {
            self.repair_error = None;
            return false;
        }
        warn!("another program changed the firewall table, restoring it");
        self.repair_error = match nftables::apply(ruleset).await {
            Ok(()) => None,
            Err(error) => {
                warn!(
                    error = format!("{error:#}"),
                    "failed to restore the firewall table"
                );
                Some(format!("{error:#}"))
            }
        };
        true
    }

    fn status(&self) -> FirewallManagedStatus {
        let error = match (&self.last_error, &self.repair_error) {
            (Some(error), Some(repair_error)) => Some(format!("{error}; {repair_error}")),
            (error, repair_error) => error.clone().or_else(|| repair_error.clone()),
        };
        FirewallManagedStatus::new(self.origin.clone(), self.config.clone())
            .with_config_version(self.config_version)
            .with_last_error(error.map(Into::into))
    }
}
