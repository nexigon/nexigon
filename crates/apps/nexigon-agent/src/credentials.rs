//! Resolve the Hub URL and deployment token from configuration or a pairing file.

use std::io::ErrorKind;
use std::path::Path;
use std::path::PathBuf;

use anyhow::Context;
use anyhow::bail;
use jiff::Timestamp;
use nexigon_ids::ids::DeploymentToken;
use serde::Deserialize;
use serde::Serialize;

use crate::config::Config;
use crate::data_path;

const CREDENTIALS_FILE_NAME: &str = "credentials.json";

/// Credentials persisted after successful pairing-key provisioning.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AgentCredentials {
    /// Hub URL selected during pairing.
    pub hub_url: String,
    /// Device-bound deployment token issued by the hub.
    pub deployment_token: DeploymentToken,
    /// Timestamp at which the credentials were written.
    pub paired_at: Timestamp,
}

impl From<AgentCredentials> for ResolvedCredentials {
    fn from(credentials: AgentCredentials) -> Self {
        Self {
            hub_url: credentials.hub_url,
            token: credentials.deployment_token,
        }
    }
}

/// Hub credentials ready to use, independent of how the device obtained them.
#[derive(Debug)]
pub(crate) struct ResolvedCredentials {
    pub(crate) hub_url: String,
    pub(crate) token: DeploymentToken,
}

/// Locate `credentials.json` in the agent data directory, resolving relative paths
/// against `config_dir`.
pub fn credentials_path(config: &Config, config_dir: &Path) -> PathBuf {
    data_path(config, config_dir).join(CREDENTIALS_FILE_NAME)
}

/// Prefer a complete configured pair over credentials persisted during provisioning.
pub(crate) async fn resolve_credentials(
    config: &Config,
    config_dir: &Path,
) -> anyhow::Result<Option<ResolvedCredentials>> {
    match (&config.hub_url, &config.token) {
        (Some(hub_url), Some(token)) => {
            return Ok(Some(ResolvedCredentials {
                hub_url: hub_url.clone().into(),
                token: token.clone(),
            }));
        }
        (Some(_), None) | (None, Some(_)) => {
            bail!("agent config must set both hub-url and token, or neither");
        }
        (None, None) => {}
    }

    let path = credentials_path(config, config_dir);
    let raw = match nexigon_common::secure_file::read_private(&path).await {
        Ok(raw) => raw,
        Err(error) if error.kind() == ErrorKind::NotFound => return Ok(None),
        Err(error) => {
            return Err(error).with_context(|| {
                format!(
                    "credentials must be a private regular file: {}",
                    path.display()
                )
            });
        }
    };
    let raw = String::from_utf8(raw)
        .with_context(|| format!("credentials are not valid UTF-8: {}", path.display()))?;
    let credentials: AgentCredentials =
        serde_json::from_str(&raw).with_context(|| format!("cannot parse {}", path.display()))?;
    Ok(Some(credentials.into()))
}
