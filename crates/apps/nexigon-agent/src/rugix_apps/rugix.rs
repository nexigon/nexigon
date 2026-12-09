//! Rugix Apps through the `rugix-ctrl apps` commands.
//!
//! [`RugixApps`] inspects the installed apps and changes them. The agent marks
//! the generations it installs with an origin naming the package version, which
//! [`AppInfo::generation_of`] uses to find the generation of a version.

use std::collections::BTreeMap;
use std::collections::BTreeSet;

use anyhow::Context;
use jiff::Timestamp;
use nexigon_api::types::repositories::PackageVersionAsset;
use nexigon_api::types::repositories::PackageVersionId;
use nexigon_api::types::rugix_apps::RugixAppExport;
use nexigon_api::types::rugix_apps::RugixAppHttpExport;
use nexigon_api::types::rugix_apps::RugixAppLogRecord;
use nexigon_api::types::rugix_apps::RugixAppWorkloadMessage;
use nexigon_api::types::rugix_apps::RugixAppWorkloadStatus;
use serde::Deserialize;
use serde::Serialize;
use serde::de::IgnoredAny;

use crate::reconcile::process::run;
use crate::reconcile::process::run_install;
use crate::reconcile::process::tool_version;

/// Rugix Ctrl executable.
const RUGIX_CTRL: &str = "rugix-ctrl";

/// Apps managed by Rugix Ctrl.
pub(crate) struct RugixApps;

/// Bundle to install as a new generation.
pub(crate) struct AppBundle<'a> {
    pub url: &'a str,
    /// Hash of the bundle for Rugix Ctrl to verify, if any.
    pub hash: Option<&'a str>,
    pub version_id: &'a PackageVersionId,
    pub asset: &'a PackageVersionAsset,
}

impl RugixApps {
    /// Version of Rugix Ctrl.
    pub(crate) async fn version(&self) -> anyhow::Result<String> {
        Ok(tool_version(&run(RUGIX_CTRL, &["--version"]).await?))
    }

    /// Information about every installed app by name.
    ///
    /// Fails if the apps cannot be listed. An app that cannot be inspected maps
    /// to its error.
    pub(crate) async fn installed(
        &self,
    ) -> anyhow::Result<BTreeMap<String, anyhow::Result<AppInfo>>> {
        let list = run(RUGIX_CTRL, &["apps", "list"]).await?;
        let list: BTreeMap<String, IgnoredAny> =
            serde_json::from_str(&list).context("failed to parse the list of apps")?;
        let mut apps = BTreeMap::new();
        for name in list.into_keys() {
            let info = self.info(&name).await.context("failed to inspect the app");
            apps.insert(name, info);
        }
        Ok(apps)
    }

    /// Information about an installed app.
    pub(crate) async fn info(&self, app: &str) -> anyhow::Result<AppInfo> {
        let info = run(RUGIX_CTRL, &["apps", "info", app]).await?;
        serde_json::from_str(&info)
            .with_context(|| format!("failed to parse the info of app {app}"))
    }

    /// Install a bundle as a new generation without activating it.
    ///
    /// Dropping the returned future interrupts the installation, which leaves
    /// an incomplete generation.
    pub(crate) async fn install(&self, bundle: AppBundle<'_>) -> anyhow::Result<()> {
        let origin = serde_json::to_string(&Origin {
            nexigon: NexigonOrigin {
                version_id: bundle.version_id.clone(),
                asset_id: Some(bundle.asset.asset_id.to_string()),
            },
        })
        .context("failed to serialize the origin of the bundle")?;
        let mut args = vec!["apps", "install", "--no-activate", "--origin", &origin];
        if let Some(hash) = bundle.hash {
            args.extend(["--bundle-hash", hash]);
        }
        args.push(bundle.url);
        run_install(RUGIX_CTRL, &args).await.map(drop)
    }

    /// Activate a generation of an app, which starts its workload.
    ///
    /// If the activation fails, Rugix Ctrl restores the previously active
    /// generation.
    pub(crate) async fn activate(&self, app: &str, generation: u64) -> anyhow::Result<()> {
        run(
            RUGIX_CTRL,
            &["apps", "activate", app, &generation.to_string()],
        )
        .await
        .map(drop)
    }

    /// Start the workload of the active generation of an app.
    pub(crate) async fn start(&self, app: &str) -> anyhow::Result<()> {
        run(RUGIX_CTRL, &["apps", "start", app]).await.map(drop)
    }

    /// Stop the workload of an app.
    pub(crate) async fn stop(&self, app: &str) -> anyhow::Result<()> {
        run(RUGIX_CTRL, &["apps", "stop", app]).await.map(drop)
    }

    /// Activate the previously active generation of an app.
    pub(crate) async fn rollback(&self, app: &str) -> anyhow::Result<()> {
        run(RUGIX_CTRL, &["apps", "rollback", app]).await.map(drop)
    }

    /// Deactivate an app, which stops its workload, also after a reboot.
    pub(crate) async fn deactivate(&self, app: &str) -> anyhow::Result<()> {
        run(RUGIX_CTRL, &["apps", "deactivate", app])
            .await
            .map(drop)
    }

    /// Remove an app, including its persistent data.
    pub(crate) async fn remove(&self, app: &str) -> anyhow::Result<()> {
        run(RUGIX_CTRL, &["apps", "remove", app]).await.map(drop)
    }

    /// Most recent log records of an app's workload, at most `lines`, in
    /// chronological order.
    ///
    /// Requires Rugix Ctrl 1.4.1 or later.
    pub(crate) async fn logs(
        &self,
        app: &str,
        lines: u32,
    ) -> anyhow::Result<Vec<RugixAppLogRecord>> {
        let output = run(
            RUGIX_CTRL,
            &["apps", "logs", "--json", "--lines", &lines.to_string(), app],
        )
        .await?;
        parse_log_records(&output)
    }

    /// Remove generations other than the active one and the `keep` most recent
    /// previously active ones, including their stored files.
    pub(crate) async fn collect_garbage(&self, app: &str, keep: u32) -> anyhow::Result<()> {
        run(
            RUGIX_CTRL,
            &["apps", "gc", "--keep", &keep.to_string(), app],
        )
        .await
        .map(drop)
    }
}

/// Output of `rugix-ctrl apps info`.
#[derive(Debug, Deserialize)]
pub(crate) struct AppInfo {
    status: RugixWorkloadStatus,
    lifecycle: Lifecycle,
    generations: Vec<Generation>,
    /// Exports of the current generation, which Rugix Ctrl reports since it
    /// supports exports.
    #[serde(default)]
    exports: Vec<Export>,
}

impl AppInfo {
    /// Exports of the active generation with a protocol that the agent
    /// supports, in the order of the app's manifest.
    pub(crate) fn exports(&self) -> Vec<RugixAppExport> {
        if !self.is_active() {
            return Vec::new();
        }
        self.exports
            .iter()
            .filter_map(|export| match export {
                Export::Http(http) => Some(RugixAppExport::Http(RugixAppHttpExport::new(
                    http.id.clone(),
                    http.title.clone(),
                    http.port,
                    http.path.clone(),
                ))),
                Export::Other => None,
            })
            .collect()
    }

    /// Ports of the exports of the active generation.
    pub(crate) fn exported_ports(&self) -> BTreeSet<u16> {
        exported_ports(&self.exports())
    }

    /// Whether a generation of the app is active.
    pub(crate) fn is_active(&self) -> bool {
        matches!(
            self.lifecycle.state,
            LifecycleState::Active | LifecycleState::Starting | LifecycleState::Stopping
        )
    }

    /// Whether the app is active but its workload does not run, for example
    /// because it exited or did not restart after a reboot.
    pub(crate) fn is_halted(&self) -> bool {
        matches!(self.lifecycle.state, LifecycleState::Active)
            && matches!(self.status, RugixWorkloadStatus::Stopped)
    }

    /// Number of the active generation, if the app is active.
    pub(crate) fn active_generation(&self) -> Option<u64> {
        self.generations
            .iter()
            .find(|generation| generation.active)
            .filter(|_| self.is_active())
            .map(|generation| generation.number)
    }

    /// Newest complete generation installed from a package version.
    pub(crate) fn generation_of(&self, version_id: &PackageVersionId) -> Option<u64> {
        self.generations
            .iter()
            .filter(|generation| generation.complete && generation.version_id() == Some(version_id))
            .map(|generation| generation.number)
            .max()
    }

    /// Generation that runs, or that Rugix Ctrl activates when the app starts.
    pub(crate) fn deployed_generation(&self) -> Option<u64> {
        self.active_generation().or_else(|| {
            self.generations
                .iter()
                .filter(|generation| generation.complete)
                .filter_map(|generation| Some((generation.last_activated?, generation.number)))
                .max()
                .map(|(_, number)| number)
        })
    }

    /// Package version that a generation was installed from, if the agent
    /// installed it.
    pub(crate) fn version_of(&self, generation: u64) -> Option<&PackageVersionId> {
        self.generations
            .iter()
            .find(|candidate| candidate.number == generation)?
            .version_id()
    }

    /// Live status of the app's workload.
    pub(crate) fn workload(&self) -> RugixAppWorkloadStatus {
        match &self.status {
            RugixWorkloadStatus::Running => RugixAppWorkloadStatus::Running,
            RugixWorkloadStatus::Unhealthy { message } => {
                RugixAppWorkloadStatus::Unhealthy(RugixAppWorkloadMessage::new(message.clone()))
            }
            RugixWorkloadStatus::Stopped => RugixAppWorkloadStatus::Stopped,
            RugixWorkloadStatus::Failed { message } => {
                RugixAppWorkloadStatus::Failed(RugixAppWorkloadMessage::new(message.clone()))
            }
            RugixWorkloadStatus::Unknown => RugixAppWorkloadStatus::Unknown,
        }
    }
}

#[derive(Debug, Deserialize)]
#[serde(tag = "state", rename_all = "lowercase")]
enum RugixWorkloadStatus {
    Running,
    Unhealthy {
        message: String,
    },
    Stopped,
    Failed {
        message: String,
    },
    #[serde(other)]
    Unknown,
}

/// Ports of HTTP exports.
pub(crate) fn exported_ports(exports: &[RugixAppExport]) -> BTreeSet<u16> {
    exports
        .iter()
        .filter_map(|export| match export {
            RugixAppExport::Http(http) => Some(http.port),
            RugixAppExport::Other(_) => None,
        })
        .collect()
}

/// Export of an app in the output of `rugix-ctrl apps info`.
#[derive(Debug, Deserialize)]
#[serde(tag = "protocol", rename_all = "lowercase")]
enum Export {
    Http(HttpExport),
    /// Export with a protocol of a later version, which the agent skips.
    #[serde(other)]
    Other,
}

#[derive(Debug, Deserialize)]
struct HttpExport {
    id: String,
    title: String,
    port: u16,
    path: String,
}

#[derive(Debug, Deserialize)]
struct Lifecycle {
    state: LifecycleState,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "lowercase")]
enum LifecycleState {
    Active,
    Starting,
    Stopping,
    #[serde(other)]
    Other,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct Generation {
    number: u64,
    complete: bool,
    active: bool,
    last_activated: Option<Timestamp>,
    origin: Option<GenerationOrigin>,
}

impl Generation {
    fn version_id(&self) -> Option<&PackageVersionId> {
        match self.origin.as_ref()? {
            GenerationOrigin::Nexigon(origin) => Some(&origin.nexigon.version_id),
            GenerationOrigin::Other(_) => None,
        }
    }
}

/// Origin of a generation, which another tool may have installed.
#[derive(Debug, Deserialize)]
#[serde(untagged)]
enum GenerationOrigin {
    Nexigon(Origin),
    Other(IgnoredAny),
}

/// Origin that the agent records with the generations it installs.
#[derive(Debug, Serialize, Deserialize)]
struct Origin {
    nexigon: NexigonOrigin,
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct NexigonOrigin {
    version_id: PackageVersionId,
    asset_id: Option<String>,
}

/// Parse the output of `rugix-ctrl apps logs --json`, one record per line.
fn parse_log_records(output: &str) -> anyhow::Result<Vec<RugixAppLogRecord>> {
    output
        .lines()
        .map(|line| serde_json::from_str(line).context("failed to parse a log record"))
        .collect()
}

#[cfg(test)]
mod tests {
    use nexigon_api::types::rugix_apps::RugixAppLogSeverity;
    use nexigon_api::types::rugix_apps::RugixAppLogStream;

    use super::*;

    /// Records of Rugix Ctrl parse with all their properties, and values that a
    /// later version of Rugix Ctrl defines are kept.
    #[test]
    fn log_records_from_rugix_ctrl() {
        let records = parse_log_records(concat!(
            r#"{"timestamp":"2026-11-18T08:30:03.123456789Z","source":"log-writer","#,
            r#""severity":"warning","stream":"stderr","generation":1,"#,
            r#""message":"structured hello","fields":{"answer":42},"truncated":true}"#,
            "\n",
            r#"{"severity":"notice","message":"plain line"}"#,
            "\n",
        ))
        .unwrap();

        let structured = &records[0];
        assert_eq!(structured.message, "structured hello");
        assert_eq!(structured.source.as_deref(), Some("log-writer"));
        assert!(matches!(
            structured.severity,
            Some(RugixAppLogSeverity::Warning)
        ));
        assert!(matches!(structured.stream, Some(RugixAppLogStream::Stderr)));
        assert_eq!(structured.generation, Some(1));
        assert_eq!(structured.truncated, Some(true));
        assert_eq!(
            serde_json::to_value(structured).unwrap()["timestamp"],
            "2026-11-18T08:30:03.123456789Z"
        );
        assert_eq!(
            serde_json::to_value(structured).unwrap()["fields"]["answer"],
            42
        );
        assert!(matches!(
            &records[1].severity,
            Some(RugixAppLogSeverity::Other(severity)) if severity == "notice"
        ));
    }

    /// Generations are found by the package version in their origin, the active
    /// generation only counts while the app is active, a deactivated app
    /// deploys its most recently activated generation, and only an active app
    /// with a stopped workload is halted.
    #[test]
    fn generations_from_app_info() {
        let version =
            |name: &str| -> PackageVersionId { format!("pkg_v_{name:1>22}").parse().unwrap() };
        let info = |lifecycle: &str| -> AppInfo {
            serde_json::from_str(&format!(
                r#"{{"name":"controller","status":{{"state":"stopped"}},
                "lifecycle":{lifecycle},"generations":[
                {{"number":1,"complete":true,"active":false,
                    "lastActivated":"2026-10-20T10:00:00.5Z",
                    "origin":{{"nexigon":{{"versionId":"{v1}"}}}}}},
                {{"number":2,"complete":true,"active":true,
                    "lastActivated":"2026-10-21T10:00:00Z",
                    "origin":{{"nexigon":{{"versionId":"{v2}","assetId":"a"}}}}}},
                {{"number":3,"complete":true,"active":false,"origin":"manual"}},
                {{"number":4,"complete":false,"active":false,
                    "origin":{{"nexigon":{{"versionId":"{v1}"}}}}}}]}}"#,
                v1 = version("a"),
                v2 = version("b"),
            ))
            .unwrap()
        };

        let active = info(r#"{"state":"active","generation":2}"#);
        assert!(active.is_active());
        assert_eq!(active.active_generation(), Some(2));
        assert_eq!(active.generation_of(&version("a")), Some(1));
        assert_eq!(active.generation_of(&version("c")), None);
        assert_eq!(active.version_of(2), Some(&version("b")));
        assert_eq!(active.version_of(3), None);
        assert!(matches!(active.workload(), RugixAppWorkloadStatus::Stopped));
        assert!(active.is_halted());

        let inactive = info(r#"{"state":"inactive"}"#);
        assert_eq!(inactive.active_generation(), None);
        assert_eq!(inactive.deployed_generation(), Some(2));
        assert!(!inactive.is_halted());

        let starting = info(r#"{"state":"starting","generation":2}"#);
        assert!(!starting.is_halted());
    }

    /// Exports of the active generation are reported in their order, exports
    /// with a protocol of a later version are skipped, and an app without an
    /// active generation exports nothing.
    #[test]
    fn exports_from_app_info() {
        let info = |lifecycle: &str| -> AppInfo {
            serde_json::from_str(&format!(
                r#"{{"name":"dashboard","status":{{"state":"running"}},
                "lifecycle":{lifecycle},"generations":[],"exports":[
                {{"protocol":"http","id":"web","title":"Web","port":8080,"path":"/"}},
                {{"protocol":"tcp","id":"ssh","port":22}},
                {{"protocol":"http","id":"docs","title":"Docs","port":8081,
                    "path":"/docs/","extensions":{{"x-nexigon":{{}}}}}}]}}"#
            ))
            .unwrap()
        };

        let active = info(r#"{"state":"active","generation":1}"#);
        let ids = active
            .exports()
            .into_iter()
            .map(|export| match export {
                RugixAppExport::Http(http) => http.id.to_string(),
                RugixAppExport::Other(other) => other.id.to_string(),
            })
            .collect::<Vec<_>>();
        assert_eq!(ids, ["web", "docs"]);
        assert_eq!(active.exported_ports(), BTreeSet::from([8080, 8081]));

        let inactive = info(r#"{"state":"inactive"}"#);
        assert!(inactive.exports().is_empty());
    }
}
