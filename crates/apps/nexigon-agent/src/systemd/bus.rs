//! Access to systemd through the system bus.
//!
//! [`Systemd`] holds a connection to the system bus and the systemd manager.
//! It lists and loads units, runs the jobs that start, stop, restart, and
//! reload units, and streams the signals with which systemd announces changes
//! of units. [`Unit`] reads the properties of a loaded unit.

use std::time::Duration;

use anyhow::Context;
use anyhow::bail;
use futures::StreamExt;
use jiff::Timestamp;
use nexigon_api::types::systemd::SystemdActiveState;
use nexigon_api::types::systemd::SystemdLoadState;
use nexigon_api::types::systemd::SystemdServiceInfo;
use nexigon_api::types::systemd::SystemdTimerInfo;
use serde::de::DeserializeOwned;
use serde::de::IntoDeserializer;
use serde::de::value::StrDeserializer;
use zbus::Connection;
use zbus::MatchRule;
use zbus::MessageStream;
use zbus::OwnedObjectPath;
use zbus::message::Type as MessageType;
use zbus::proxy::CacheProperties;

/// Well-known bus name of systemd.
const SYSTEMD_SERVICE: &str = "org.freedesktop.systemd1";
/// Object path below which systemd places its units.
const UNIT_PATH_NAMESPACE: &str = "/org/freedesktop/systemd1/unit";

/// Connection to systemd.
pub(crate) struct Systemd {
    connection: Connection,
    manager: ManagerProxy<'static>,
}

impl Systemd {
    /// Connect to systemd through the system bus and subscribe to its signals.
    pub(crate) async fn connect() -> anyhow::Result<Self> {
        let connection = Connection::system()
            .await
            .context("failed to connect to the system bus")?;
        let manager = ManagerProxy::builder(&connection)
            .cache_properties(CacheProperties::No)
            .build()
            .await
            .context("failed to create a proxy of the systemd manager")?;
        // systemd only sends the signals of units and jobs to subscribed clients.
        manager
            .subscribe()
            .await
            .context("failed to subscribe to the signals of systemd")?;
        Ok(Self {
            connection,
            manager,
        })
    }

    /// Version of systemd.
    pub(crate) async fn version(&self) -> anyhow::Result<String> {
        Ok(self.manager.version().await?)
    }

    /// Overall state of the system, such as `running` or `degraded`.
    pub(crate) async fn system_state(&self) -> anyhow::Result<String> {
        Ok(self.manager.system_state().await?)
    }

    /// Units that systemd has loaded.
    pub(crate) async fn list_units(&self) -> anyhow::Result<Vec<ListedUnit>> {
        let units = self
            .manager
            .list_units()
            .await
            .context("failed to list units")?;
        Ok(units
            .into_iter()
            .map(
                |(name, description, load, active, sub, _, path, _, _, _)| ListedUnit {
                    name,
                    description,
                    load: parse_state(&load),
                    active: parse_state(&active),
                    sub,
                    path,
                },
            )
            .collect())
    }

    /// Name of the unit that runs the given process, if any.
    pub(crate) async fn unit_of_process(&self, pid: u32) -> anyhow::Result<Option<String>> {
        match self.manager.get_unit_by_pid(pid).await {
            Ok(path) => Ok(Some(self.unit_at(path).await?.id().await?)),
            Err(zbus::Error::MethodError(name, _, _))
                if name.as_str() == "org.freedesktop.systemd1.NoUnitForPID" =>
            {
                Ok(None)
            }
            Err(error) => Err(error).context("failed to determine the unit of a process"),
        }
    }

    /// Load a unit, which succeeds for units without configuration as well.
    pub(crate) async fn load(&self, name: &str) -> anyhow::Result<Unit> {
        let path = self
            .manager
            .load_unit(name)
            .await
            .with_context(|| format!("failed to load unit {name}"))?;
        self.unit_at(path).await
    }

    /// Unit at a path returned by systemd.
    pub(crate) async fn unit_at(&self, path: OwnedObjectPath) -> anyhow::Result<Unit> {
        let unit = UnitProxy::builder(&self.connection)
            .path(path.clone())
            .cache_properties(CacheProperties::No)
            .build()
            .await
            .context("failed to create a proxy of a unit")?;
        Ok(Unit {
            connection: self.connection.clone(),
            path,
            unit,
        })
    }

    /// Run a job for a unit and wait until it finishes, at most for `timeout`.
    pub(crate) async fn run_job(
        &self,
        kind: JobKind,
        unit: &str,
        timeout: Duration,
    ) -> anyhow::Result<()> {
        // Listen before queueing the job, so that its removal cannot be missed.
        let mut removed = self
            .manager
            .receive_job_removed()
            .await
            .context("failed to listen for finished jobs")?;
        let job = match kind {
            JobKind::Start => self.manager.start_unit(unit, "replace").await,
            JobKind::Stop => self.manager.stop_unit(unit, "replace").await,
            JobKind::Restart => self.manager.restart_unit(unit, "replace").await,
            JobKind::Reload => self.manager.reload_unit(unit, "replace").await,
        }
        .map_err(|error| {
            anyhow::anyhow!("failed to {} {unit}: {}", kind.verb(), bus_error(&error))
        })?;
        let result = tokio::time::timeout(timeout, async {
            while let Some(signal) = removed.next().await {
                let args = signal
                    .args()
                    .context("received an invalid signal of a finished job")?;
                if args.job == job {
                    return Ok(args.result);
                }
            }
            bail!("the system bus closed the connection")
        })
        .await
        .map_err(|_| {
            anyhow::anyhow!(
                "the job to {} {unit} did not finish within {} seconds and continues in the background",
                kind.verb(),
                timeout.as_secs()
            )
        })??;
        match result.as_str() {
            "done" => Ok(()),
            result => bail!(
                "failed to {} {unit}: the job result is {result}",
                kind.verb()
            ),
        }
    }

    /// Stream of the signals with which systemd announces changes of units.
    pub(crate) async fn unit_changes(&self) -> anyhow::Result<MessageStream> {
        let rule = MatchRule::builder()
            .msg_type(MessageType::Signal)
            .sender(SYSTEMD_SERVICE)
            .interface("org.freedesktop.DBus.Properties")
            .member("PropertiesChanged")
            .path_namespace(UNIT_PATH_NAMESPACE)
            .build()?;
        MessageStream::for_match_rule(rule, &self.connection, None)
            .await
            .context("failed to listen for changes of units")
    }
}

/// Unit as listed by systemd.
pub(crate) struct ListedUnit {
    pub(crate) name: String,
    pub(crate) description: String,
    pub(crate) load: SystemdLoadState,
    pub(crate) active: SystemdActiveState,
    pub(crate) sub: String,
    pub(crate) path: OwnedObjectPath,
}

impl ListedUnit {
    /// Whether the unit is a timer.
    pub(crate) fn is_timer(&self) -> bool {
        self.name.ends_with(".timer")
    }
}

/// Job that changes the state of a unit.
#[derive(Debug, Clone, Copy)]
pub(crate) enum JobKind {
    Start,
    Stop,
    Restart,
    Reload,
}

impl JobKind {
    fn verb(self) -> &'static str {
        match self {
            Self::Start => "start",
            Self::Stop => "stop",
            Self::Restart => "restart",
            Self::Reload => "reload",
        }
    }
}

/// Unit loaded by systemd.
pub(crate) struct Unit {
    connection: Connection,
    path: OwnedObjectPath,
    unit: UnitProxy<'static>,
}

impl Unit {
    /// Primary name of the unit, which resolves aliases.
    pub(crate) async fn id(&self) -> anyhow::Result<String> {
        Ok(self.unit.id().await?)
    }

    pub(crate) async fn description(&self) -> anyhow::Result<String> {
        Ok(self.unit.description().await?)
    }

    pub(crate) async fn load_state(&self) -> anyhow::Result<SystemdLoadState> {
        Ok(parse_state(&self.unit.load_state().await?))
    }

    pub(crate) async fn active_state(&self) -> anyhow::Result<SystemdActiveState> {
        Ok(parse_state(&self.unit.active_state().await?))
    }

    pub(crate) async fn sub_state(&self) -> anyhow::Result<String> {
        Ok(self.unit.sub_state().await?)
    }

    /// Enablement state of the unit file, if systemd knows one.
    pub(crate) async fn unit_file_state(&self) -> anyhow::Result<Option<String>> {
        Ok(non_empty(self.unit.unit_file_state().await?))
    }

    pub(crate) async fn fragment_path(&self) -> anyhow::Result<Option<String>> {
        Ok(non_empty(self.unit.fragment_path().await?))
    }

    /// Time at which the unit entered its current activation state.
    pub(crate) async fn state_changed_at(&self) -> anyhow::Result<Option<Timestamp>> {
        Ok(timestamp(self.unit.state_change_timestamp().await?))
    }

    pub(crate) async fn can_start(&self) -> anyhow::Result<bool> {
        Ok(self.unit.can_start().await?)
    }

    pub(crate) async fn can_stop(&self) -> anyhow::Result<bool> {
        Ok(self.unit.can_stop().await?)
    }

    pub(crate) async fn can_reload(&self) -> anyhow::Result<bool> {
        Ok(self.unit.can_reload().await?)
    }

    /// State of the unit's service, which the unit must be.
    pub(crate) async fn service_info(&self) -> anyhow::Result<SystemdServiceInfo> {
        let service = ServiceProxy::builder(&self.connection)
            .path(self.path.clone())
            .cache_properties(CacheProperties::No)
            .build()
            .await?;
        let main_pid = service.main_pid().await?;
        let memory = service.memory_current().await?;
        Ok(SystemdServiceInfo::new()
            .with_main_pid((main_pid != 0).then_some(main_pid))
            // systemd reports the largest value if it does not know the memory.
            .with_memory_bytes((memory != u64::MAX).then_some(memory))
            .with_restarts(Some(service.n_restarts().await?))
            .with_result(non_empty(service.result().await?).map(Into::into))
            .with_exit_status(Some(service.exec_main_status().await?)))
    }

    /// Schedule of the unit's timer, which the unit must be.
    pub(crate) async fn timer_info(&self) -> anyhow::Result<SystemdTimerInfo> {
        let timer = TimerProxy::builder(&self.connection)
            .path(self.path.clone())
            .cache_properties(CacheProperties::No)
            .build()
            .await?;
        // A timer elapses next on the calendar, after a monotonic delay, or at
        // whichever of the two comes first.
        let next_elapse_at = [
            timestamp(timer.next_elapse_usec_realtime().await?),
            monotonic_timestamp(timer.next_elapse_usec_monotonic().await?),
        ]
        .into_iter()
        .flatten()
        .min();
        Ok(SystemdTimerInfo::new()
            .with_unit(non_empty(timer.unit().await?).map(Into::into))
            .with_next_elapse_at(next_elapse_at.map(Into::into))
            .with_last_trigger_at(timestamp(timer.last_trigger_usec().await?).map(Into::into)))
    }
}

/// Convert a state that systemd reports as a string.
///
/// The states fall back to `Other` for strings that they do not know.
pub(crate) fn parse_state<T: DeserializeOwned>(state: &str) -> T {
    let deserializer: StrDeserializer<'_, serde::de::value::Error> = state.into_deserializer();
    T::deserialize(deserializer).expect("systemd states fall back to `Other` for unknown strings")
}

/// Message of a D-Bus error without its name.
fn bus_error(error: &zbus::Error) -> String {
    match error {
        zbus::Error::MethodError(_, Some(message), _) => message.clone(),
        error => error.to_string(),
    }
}

/// Timestamp from microseconds since the Unix epoch, where zero means never.
fn timestamp(micros: u64) -> Option<Timestamp> {
    if micros == 0 {
        return None;
    }
    Timestamp::from_microsecond(i64::try_from(micros).ok()?).ok()
}

/// Timestamp of a time in microseconds on the monotonic clock, which counts
/// from boot, where zero means never.
#[cfg(target_os = "linux")]
fn monotonic_timestamp(micros: u64) -> Option<Timestamp> {
    if micros == 0 {
        return None;
    }
    let micros = i64::try_from(micros).ok()?;
    let now = nix::time::clock_gettime(nix::time::ClockId::CLOCK_MONOTONIC).ok()?;
    let now_micros = now.tv_sec() * 1_000_000 + now.tv_nsec() / 1_000;
    let offset = micros - now_micros;
    Timestamp::now()
        .checked_add(jiff::SignedDuration::from_micros(offset))
        .ok()
}

/// systemd only runs on Linux.
#[cfg(not(target_os = "linux"))]
fn monotonic_timestamp(_micros: u64) -> Option<Timestamp> {
    None
}

fn non_empty(value: String) -> Option<String> {
    (!value.is_empty()).then_some(value)
}

/// Unit listed by `ListUnits`: name, description, load state, active state,
/// sub state, followed unit, object path, job ID, job type, and job path.
type ListUnitsEntry = (
    String,
    String,
    String,
    String,
    String,
    String,
    OwnedObjectPath,
    u32,
    String,
    OwnedObjectPath,
);

#[zbus::proxy(
    interface = "org.freedesktop.systemd1.Manager",
    default_service = "org.freedesktop.systemd1",
    default_path = "/org/freedesktop/systemd1"
)]
trait Manager {
    fn list_units(&self) -> zbus::Result<Vec<ListUnitsEntry>>;

    fn load_unit(&self, name: &str) -> zbus::Result<OwnedObjectPath>;

    #[zbus(name = "GetUnitByPID")]
    fn get_unit_by_pid(&self, pid: u32) -> zbus::Result<OwnedObjectPath>;

    fn start_unit(&self, name: &str, mode: &str) -> zbus::Result<OwnedObjectPath>;

    fn stop_unit(&self, name: &str, mode: &str) -> zbus::Result<OwnedObjectPath>;

    fn restart_unit(&self, name: &str, mode: &str) -> zbus::Result<OwnedObjectPath>;

    fn reload_unit(&self, name: &str, mode: &str) -> zbus::Result<OwnedObjectPath>;

    fn subscribe(&self) -> zbus::Result<()>;

    #[zbus(signal)]
    fn job_removed(
        &self,
        id: u32,
        job: OwnedObjectPath,
        unit: String,
        result: String,
    ) -> zbus::Result<()>;

    #[zbus(property)]
    fn version(&self) -> zbus::Result<String>;

    #[zbus(property)]
    fn system_state(&self) -> zbus::Result<String>;
}

#[zbus::proxy(
    interface = "org.freedesktop.systemd1.Unit",
    default_service = "org.freedesktop.systemd1"
)]
trait Unit {
    #[zbus(property)]
    fn id(&self) -> zbus::Result<String>;

    #[zbus(property)]
    fn description(&self) -> zbus::Result<String>;

    #[zbus(property)]
    fn load_state(&self) -> zbus::Result<String>;

    #[zbus(property)]
    fn active_state(&self) -> zbus::Result<String>;

    #[zbus(property)]
    fn sub_state(&self) -> zbus::Result<String>;

    #[zbus(property)]
    fn unit_file_state(&self) -> zbus::Result<String>;

    #[zbus(property)]
    fn fragment_path(&self) -> zbus::Result<String>;

    #[zbus(property)]
    fn state_change_timestamp(&self) -> zbus::Result<u64>;

    #[zbus(property)]
    fn can_start(&self) -> zbus::Result<bool>;

    #[zbus(property)]
    fn can_stop(&self) -> zbus::Result<bool>;

    #[zbus(property)]
    fn can_reload(&self) -> zbus::Result<bool>;
}

#[zbus::proxy(
    interface = "org.freedesktop.systemd1.Service",
    default_service = "org.freedesktop.systemd1"
)]
trait Service {
    #[zbus(property, name = "MainPID")]
    fn main_pid(&self) -> zbus::Result<u32>;

    #[zbus(property)]
    fn memory_current(&self) -> zbus::Result<u64>;

    #[zbus(property, name = "NRestarts")]
    fn n_restarts(&self) -> zbus::Result<u32>;

    #[zbus(property)]
    fn result(&self) -> zbus::Result<String>;

    #[zbus(property)]
    fn exec_main_status(&self) -> zbus::Result<i32>;
}

#[zbus::proxy(
    interface = "org.freedesktop.systemd1.Timer",
    default_service = "org.freedesktop.systemd1"
)]
trait Timer {
    #[zbus(property)]
    fn unit(&self) -> zbus::Result<String>;

    #[zbus(property, name = "NextElapseUSecRealtime")]
    fn next_elapse_usec_realtime(&self) -> zbus::Result<u64>;

    #[zbus(property, name = "NextElapseUSecMonotonic")]
    fn next_elapse_usec_monotonic(&self) -> zbus::Result<u64>;

    #[zbus(property, name = "LastTriggerUSec")]
    fn last_trigger_usec(&self) -> zbus::Result<u64>;
}
