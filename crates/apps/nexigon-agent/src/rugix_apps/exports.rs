//! TCP forwarding to the ports of app exports.
//!
//! With `allow-exports`, the agent permits TCP forwarding to the ports of the
//! exports that the active generations of the apps declare. The checks record
//! these ports with [`AppExportPorts::update`]. Before forwarding a connection to a
//! port that only an app export permits, [`AppExportPorts::permits`] confirms with
//! Rugix Ctrl that an app still exports the port, unless it did so recently.
//! Thereby, a port does not stay reachable until the next check after its app
//! stopped exporting it, for example, because someone deactivated the app on the
//! device.

use std::collections::BTreeMap;
use std::collections::BTreeSet;
use std::sync::Arc;
use std::time::Duration;
use std::time::Instant;

use tracing::warn;

use super::rugix::RugixApps;

/// Time during which a confirmation that an app exports its ports holds.
const CONFIRMATION_TTL: Duration = Duration::from_secs(10);

/// Ports that the apps export, shared between the checks and the forwarding.
#[derive(Clone, Default)]
pub(crate) struct AppExportPorts {
    apps: Arc<std::sync::Mutex<BTreeMap<String, ExportedPorts>>>,
    /// Serializes confirmations, so that the connections of a browser that
    /// opens several at once share one confirmation.
    confirmation: Arc<tokio::sync::Mutex<()>>,
}

/// Ports that an app exports.
struct ExportedPorts {
    ports: BTreeSet<u16>,
    /// When Rugix Ctrl last confirmed the ports, if it did since the last check.
    confirmed_at: Option<Instant>,
}

impl AppExportPorts {
    /// Replace the exported ports with those that a check observed, by app.
    pub(crate) fn update(&self, apps: BTreeMap<String, BTreeSet<u16>>) {
        *self.lock() = apps
            .into_iter()
            .filter(|(_, ports)| !ports.is_empty())
            .map(|(app, ports)| {
                let exported = ExportedPorts {
                    ports,
                    confirmed_at: None,
                };
                (app, exported)
            })
            .collect();
    }

    /// Whether an app exports `port`, as confirmed with Rugix Ctrl.
    pub(crate) async fn permits(&self, port: u16) -> bool {
        if self.recently_confirmed(port) {
            return true;
        }
        let _confirmation = self.confirmation.lock().await;
        if self.recently_confirmed(port) {
            return true;
        }
        let candidates = self
            .lock()
            .iter()
            .filter(|(_, exported)| exported.ports.contains(&port))
            .map(|(app, _)| app.clone())
            .collect::<Vec<_>>();
        for app in candidates {
            let ports = match RugixApps.info(&app).await {
                Ok(info) => info.exported_ports(),
                Err(error) => {
                    warn!(
                        app,
                        error = format!("{error:#}"),
                        "failed to confirm the app's exports"
                    );
                    continue;
                }
            };
            let exports_port = ports.contains(&port);
            self.lock().insert(
                app,
                ExportedPorts {
                    ports,
                    confirmed_at: Some(Instant::now()),
                },
            );
            if exports_port {
                return true;
            }
        }
        false
    }

    /// Whether Rugix Ctrl recently confirmed that an app exports `port`.
    fn recently_confirmed(&self, port: u16) -> bool {
        self.lock().values().any(|exported| {
            exported.ports.contains(&port)
                && exported
                    .confirmed_at
                    .is_some_and(|at| at.elapsed() < CONFIRMATION_TTL)
        })
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, BTreeMap<String, ExportedPorts>> {
        self.apps.lock().unwrap_or_else(|error| error.into_inner())
    }
}
