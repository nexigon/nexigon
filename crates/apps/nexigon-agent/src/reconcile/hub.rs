//! Access to Nexigon Hub for the reconciliation loops.
//!
//! [`Hub`] reads and writes the device's properties, resolves version paths,
//! looks up package versions and their assets, and publishes device events.

use std::collections::HashMap;

use anyhow::Context;
use anyhow::anyhow;
use jiff::Timestamp;
use nexigon_api::Action;
use nexigon_api::types::DeviceGroupMarker;
use nexigon_api::types::devices::DeviceEvent;
use nexigon_api::types::devices::DeviceEventSeverity;
use nexigon_api::types::devices::DeviceProperty;
use nexigon_api::types::devices::GetDevicePropertyAction;
use nexigon_api::types::devices::GetDevicePropertyOutput;
use nexigon_api::types::devices::PublishDeviceEventsAction;
use nexigon_api::types::devices::SetDevicePropertyAction;
use nexigon_api::types::devices::SetDevicePropertyOutput;
use nexigon_api::types::repositories::GetPackageVersionDetailsAction;
use nexigon_api::types::repositories::GetPackageVersionDetailsOutput;
use nexigon_api::types::repositories::IssueAssetDownloadUrlAction;
use nexigon_api::types::repositories::PackageVersionAsset;
use nexigon_api::types::repositories::PackageVersionId;
use nexigon_api::types::repositories::RepositoryAssetStatus;
use nexigon_api::types::repositories::ResolvePackageVersionByPathAction;
use nexigon_api::types::repositories::ResolvePackageVersionByPathOutput;
use nexigon_client::Execute;
use nexigon_ids::Generate;
use nexigon_ids::ids::DeviceEventId;
use nexigon_ids::ids::DeviceId;
use serde::Deserialize;
use serde::Serialize;
use serde::de::DeserializeOwned;
use tracing::warn;

use crate::device_api::DeviceExecutor;
use crate::hub_link::LinkExecutor;

/// Nexigon Hub as seen by one device.
pub(crate) struct Hub<E = LinkExecutor> {
    executor: DeviceExecutor<E>,
    device_id: DeviceId,
    /// Package versions fetched since the cache was last cleared.
    details: HashMap<PackageVersionId, GetPackageVersionDetailsOutput>,
}

/// Result of a conditional property write.
pub(crate) enum PropertyWrite {
    /// The property has been written. Nexigon Hub 2026.3 and earlier do not
    /// report its new version.
    Written { version: Option<u64> },
    /// The property changed or was deleted since the expected version.
    Conflict,
}

impl<E: Execute> Hub<E> {
    pub(crate) fn new(executor: DeviceExecutor<E>, device_id: DeviceId) -> Self {
        Self {
            executor,
            device_id,
            details: HashMap::new(),
        }
    }

    pub(crate) fn device_id(&self) -> &DeviceId {
        &self.device_id
    }

    /// Forget fetched package versions, which may be deleted or rebased later.
    pub(crate) fn clear_cache(&mut self) {
        self.details.clear();
    }

    #[cfg(all(target_os = "linux", feature = "network"))]
    pub(crate) async fn require_network_management(&mut self) -> anyhow::Result<()> {
        self.executor.identity().await?.require_network_management()
    }

    /// Read a device property, or return `None` if it does not exist.
    pub(crate) async fn property(&mut self, name: &str) -> anyhow::Result<Option<DeviceProperty>> {
        let output = call(
            &mut self.executor,
            GetDevicePropertyAction::new(self.device_id.clone(), name.to_owned()),
        )
        .await?;
        Ok(match output {
            GetDevicePropertyOutput::Found(property) => Some(property),
            GetDevicePropertyOutput::NotFound => None,
        })
    }

    /// Write a device property.
    ///
    /// With an expected version, the write only succeeds if the property still
    /// has that version.
    pub(crate) async fn set_property(
        &mut self,
        name: &str,
        value: &impl Serialize,
        expected_version: Option<u64>,
    ) -> anyhow::Result<PropertyWrite> {
        let value = serde_json::to_value(value)
            .with_context(|| format!("failed to serialize property {name}"))?;
        let action =
            SetDevicePropertyAction::new(self.device_id.clone(), name.to_owned(), value.into())
                .with_expected_version(expected_version);
        match call(&mut self.executor, action).await? {
            SetDevicePropertyOutput::Set(success) => Ok(PropertyWrite::Written {
                version: success.version,
            }),
            SetDevicePropertyOutput::VersionConflict(_) | SetDevicePropertyOutput::Deleted => {
                Ok(PropertyWrite::Conflict)
            }
        }
    }

    /// Resolve a version path, or return `None` if it is invalid or does not exist.
    ///
    /// Nexigon Hub errors propagate so callers can retry the check.
    pub(crate) async fn resolve(
        &mut self,
        path: &VersionPath,
    ) -> anyhow::Result<Option<PackageVersionId>> {
        let action = ResolvePackageVersionByPathAction::new(
            path.repository.clone(),
            path.package.clone(),
            path.version.clone(),
        );
        // Image versions need not be valid repository tags.
        if sidex::validation::validate(&action).is_err() {
            return Ok(None);
        }
        Ok(match call(&mut self.executor, action).await? {
            ResolvePackageVersionByPathOutput::Found(found) => Some(found.version_id),
            ResolvePackageVersionByPathOutput::NotFound => None,
        })
    }

    pub(crate) async fn version_details(
        &mut self,
        version_id: &PackageVersionId,
    ) -> anyhow::Result<&GetPackageVersionDetailsOutput> {
        if !self.details.contains_key(version_id) {
            let details = call(
                &mut self.executor,
                GetPackageVersionDetailsAction::new(version_id.clone()),
            )
            .await?;
            self.details.insert(version_id.clone(), details);
        }
        Ok(&self.details[version_id])
    }

    /// Asset of a version with the given filename, if it has been uploaded.
    pub(crate) async fn available_asset(
        &mut self,
        version_id: &PackageVersionId,
        filename: &str,
    ) -> anyhow::Result<Option<PackageVersionAsset>> {
        Ok(self
            .version_details(version_id)
            .await?
            .assets
            .iter()
            .find(|asset| {
                *asset.filename == *filename
                    && matches!(asset.status, RepositoryAssetStatus::Available)
            })
            .cloned())
    }

    /// Issue a URL from which the device can download an asset.
    pub(crate) async fn download_url(
        &mut self,
        asset: &PackageVersionAsset,
    ) -> anyhow::Result<String> {
        let action = IssueAssetDownloadUrlAction::new(asset.asset_id.clone())
            .with_filename(Some(asset.filename.clone()));
        Ok(call(&mut self.executor, action).await?.url.to_string())
    }

    /// Publish a device event, logging failures instead of failing the caller.
    pub(crate) async fn event(
        &mut self,
        category: &str,
        severity: DeviceEventSeverity,
        message: &str,
        attributes: sidex::types::Map<sidex::types::Str, sidex::types::JsonValue>,
    ) {
        let event = DeviceEvent::new(
            DeviceEventId::generate(),
            severity,
            message.into(),
            attributes,
            Timestamp::now().into(),
        )
        .with_category(Some(category.into()));
        let action = PublishDeviceEventsAction::new(self.device_id.clone(), vec![event].into());
        if let Err(error) = call(&mut self.executor, action).await {
            warn!(?error, "failed to publish a device event");
        }
    }
}

/// Repository, package, and tag or ID of a version.
#[derive(Debug, Clone)]
pub(crate) struct VersionPath {
    pub repository: String,
    pub package: String,
    pub version: String,
}

impl VersionPath {
    pub(crate) fn parse(path: &str) -> anyhow::Result<Self> {
        let mut parts = path.split('/');
        match (parts.next(), parts.next(), parts.next(), parts.next()) {
            (Some(repository), Some(package), Some(version), None)
                if !repository.is_empty() && !package.is_empty() && !version.is_empty() =>
            {
                Ok(Self {
                    repository: repository.to_owned(),
                    package: package.to_owned(),
                    version: version.to_owned(),
                })
            }
            _ => Err(anyhow!(
                "invalid version path {path:?}, expected <repository>/<package>/<version>"
            )),
        }
    }

    pub(crate) fn with_version(&self, version: &str) -> Self {
        Self {
            version: version.to_owned(),
            ..self.clone()
        }
    }
}

impl std::fmt::Display for VersionPath {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}/{}/{}", self.repository, self.package, self.version)
    }
}

/// Format version of the configuration and status properties that the agent
/// reads and writes.
pub(crate) const FORMAT_VERSION: u32 = 1;

/// A property has a format version that the agent does not support.
#[derive(Debug, thiserror::Error)]
#[error("the property has format version {0}, which this version of the agent does not support")]
pub(crate) struct UnsupportedFormat(pub u64);

impl UnsupportedFormat {
    /// Explanation for the status when the configuration has the format version.
    pub(crate) fn config_message(&self) -> String {
        format!(
            "The configuration has format version {}, which this version of the agent does not support.",
            self.0
        )
    }
}

/// Check that the agent supports the format version of a property value.
///
/// A property without a format version has version 1. A format version that is
/// no integer passes, so that decoding the property reports it.
pub(crate) fn check_format(value: &serde_json::Value) -> Result<(), UnsupportedFormat> {
    let version = match value.get("formatVersion") {
        Some(serde_json::Value::Number(version)) => version.as_u64(),
        // Decoders accept integers as decimal strings.
        Some(serde_json::Value::String(version)) => version.parse().ok(),
        _ => None,
    };
    match version {
        Some(version) if version != u64::from(FORMAT_VERSION) => Err(UnsupportedFormat(version)),
        _ => Ok(()),
    }
}

/// Hash of a Rugix bundle from the metadata of its asset, if any.
pub(crate) fn rugix_bundle_hash(asset: &PackageVersionAsset) -> Option<String> {
    metadata::<AssetMetadata>(&asset.metadata)?
        .rugix?
        .bundle_hash
}

/// Truncate a text, such as an error chain, to fit into an event attribute.
///
/// Nexigon Hub rejects events above its size limit, 4 KiB by default, so the Agent
/// keeps at most [`MAX_EVENT_TEXT_BYTES`] of a text in its own events.
pub(crate) fn truncate_event_text(text: &str) -> &str {
    &text[..text.floor_char_boundary(MAX_EVENT_TEXT_BYTES)]
}

/// Maximum size of a text in an event attribute in bytes.
const MAX_EVENT_TEXT_BYTES: usize = 2048;

/// Read the metadata of a version or asset, or `None` if it does not match.
pub(crate) fn metadata<T: DeserializeOwned>(metadata: &impl Serialize) -> Option<T> {
    serde_json::to_value(metadata)
        .and_then(serde_json::from_value)
        .ok()
}

/// Metadata of a bundle asset.
#[derive(Deserialize)]
struct AssetMetadata {
    rugix: Option<RugixAssetMetadata>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct RugixAssetMetadata {
    /// Hash of the bundle for Rugix Ctrl to verify.
    bundle_hash: Option<String>,
}

/// Execute an action, failing if Nexigon Hub is unreachable or rejects it.
///
/// Action futures are large. Boxing them keeps the futures of checks small,
/// which would otherwise overflow the stack of unoptimized builds.
async fn call<A: Action + DeviceGroupMarker>(
    executor: &mut DeviceExecutor<impl Execute>,
    action: A,
) -> anyhow::Result<A::Output> {
    Box::pin(executor.execute(action))
        .await
        .context("failed to reach Nexigon Hub")?
        .map_err(|error| anyhow!("Nexigon Hub rejected the request: {}", error.message))
}

#[cfg(test)]
mod tests {
    use std::any::Any;
    use std::collections::VecDeque;

    use nexigon_api::types::errors::ActionError;
    use nexigon_api::types::errors::ActionErrorKind;
    use nexigon_api::types::repositories::ResolvePackageVersionByPathSuccess;
    use nexigon_client::ExecutionResult;
    use nexigon_ids::ids::PackageId;
    use nexigon_ids::ids::RepositoryId;

    use super::*;

    /// Rejected lookups remain errors, and a later successful lookup can recover.
    #[tokio::test]
    async fn resolution_errors_are_not_missing_versions() {
        let version_id = PackageVersionId::generate();
        let found =
            ResolvePackageVersionByPathOutput::Found(ResolvePackageVersionByPathSuccess::new(
                RepositoryId::generate(),
                PackageId::generate(),
                version_id.clone(),
            ));
        let mut responses = VecDeque::new();
        for kind in [
            ActionErrorKind::Unavailable,
            ActionErrorKind::RateLimited,
            ActionErrorKind::Internal,
            ActionErrorKind::Forbidden,
        ] {
            responses.push_back(Err(ActionError::new(kind, "lookup rejected".to_owned())));
        }
        responses.push_back(Ok(ResolvePackageVersionByPathOutput::NotFound));
        responses.push_back(Ok(found));
        let executor = DeviceExecutor::new(ResolutionExecutor(responses));
        let mut hub = Hub::new(executor, DeviceId::generate());
        let path = VersionPath::parse("repository/package/stable").unwrap();
        for _ in 0..4 {
            let error = hub.resolve(&path).await.unwrap_err();
            assert!(error.to_string().contains("lookup rejected"));
        }
        assert!(hub.resolve(&path).await.unwrap().is_none());
        assert_eq!(hub.resolve(&path).await.unwrap(), Some(version_id));
    }

    /// Properties without a format version have version 1.
    #[test]
    fn format_versions() {
        let check = |value: &str| check_format(&serde_json::from_str(value).unwrap()).is_ok();
        assert!(check(r#"{}"#));
        assert!(check(r#"{"formatVersion":1}"#));
        assert!(!check(r#"{"formatVersion":2}"#));
        assert!(!check(r#"{"formatVersion":0}"#));
        assert!(!check(r#"{"formatVersion":"2"}"#));
        assert!(check(r#"{"formatVersion":null}"#));
        assert!(check(r#"[]"#));
    }

    /// An image version that cannot be a tag needs no request to Nexigon Hub.
    #[tokio::test]
    async fn invalid_image_version_does_not_resolve() {
        let executor = DeviceExecutor::new(ResolutionExecutor(VecDeque::new()));
        let mut hub = Hub::new(executor, DeviceId::generate());
        let path = VersionPath::parse("repository/package/image version").unwrap();
        assert!(hub.resolve(&path).await.unwrap().is_none());
    }

    struct ResolutionExecutor(VecDeque<Result<ResolvePackageVersionByPathOutput, ActionError>>);

    impl Execute for ResolutionExecutor {
        async fn execute<A: Action>(&mut self, _action: A) -> ExecutionResult<A::Output> {
            assert_eq!(A::NAME, ResolvePackageVersionByPathAction::NAME);
            Ok(self
                .0
                .pop_front()
                .expect("unexpected lookup")
                .map(|output| {
                    let output: Box<dyn Any> = Box::new(output);
                    *output.downcast::<A::Output>().unwrap()
                }))
        }
    }
}
