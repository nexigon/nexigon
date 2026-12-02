//! The configuration that the agent last applied, persisted across reboots.

use std::io::ErrorKind;
use std::path::Path;
use std::path::PathBuf;

use anyhow::Context;

use crate::config::firewall::FirewallState;

const STATE_FILE: &str = "firewall.json";

/// Path of the state file in the agent's data directory.
pub(crate) fn path(data_path: &Path) -> PathBuf {
    data_path.join(STATE_FILE)
}

/// Load the state, or return `None` if the agent has not saved any.
pub(crate) async fn load(data_path: &Path) -> anyhow::Result<Option<FirewallState>> {
    let path = path(data_path);
    let raw = match nexigon_common::secure_file::read_private(&path).await {
        Ok(raw) => raw,
        Err(error) if error.kind() == ErrorKind::NotFound => return Ok(None),
        Err(error) => {
            return Err(error).with_context(|| format!("failed to read {}", path.display()));
        }
    };
    serde_json::from_slice(&raw)
        .map(Some)
        .with_context(|| format!("failed to parse {}", path.display()))
}

/// Save the state atomically.
pub(crate) async fn save(data_path: &Path, state: &FirewallState) -> anyhow::Result<()> {
    let path = path(data_path);
    let raw = serde_json::to_vec(state).context("failed to serialize the firewall state")?;
    tokio::fs::create_dir_all(data_path)
        .await
        .with_context(|| format!("failed to create {}", data_path.display()))?;
    nexigon_common::secure_file::write_private(&path, raw, false)
        .await
        .with_context(|| format!("failed to write {}", path.display()))
}

pub(crate) async fn delete(data_path: &Path) -> anyhow::Result<()> {
    let path = path(data_path);
    match tokio::fs::remove_file(&path).await {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == ErrorKind::NotFound => Ok(()),
        Err(error) => Err(error).with_context(|| format!("failed to delete {}", path.display())),
    }
}
