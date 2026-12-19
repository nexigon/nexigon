//! Resolve complete IDs locally and look up repository names and paths through the Hub.

use anyhow::Context;
use anyhow::bail;
use nexigon_api::types::repositories::GetPackageVersionDetailsAction;
use nexigon_api::types::repositories::GetPackageVersionDetailsOutput;
use nexigon_api::types::repositories::RepositoryAssetId;
use nexigon_api::types::repositories::ResolvePackageByPathAction;
use nexigon_api::types::repositories::ResolvePackageByPathOutput;
use nexigon_api::types::repositories::ResolvePackageVersionAssetByPathAction;
use nexigon_api::types::repositories::ResolvePackageVersionAssetByPathOutput;
use nexigon_api::types::repositories::ResolvePackageVersionByPathAction;
use nexigon_api::types::repositories::ResolvePackageVersionByPathOutput;
use nexigon_api::types::repositories::ResolveRepositoryNameAction;
use nexigon_api::types::repositories::ResolveRepositoryNameOutput;
use nexigon_ids::ids::PackageId;
use nexigon_ids::ids::PackageVersionId;
use nexigon_ids::ids::RepositoryId;
use nexigon_rpc::Execute;

use crate::AssetPath;
use crate::PackagePath;
use crate::VersionPath;

/// Return the Hub response, including a possible `NotFound` result.
pub(crate) async fn lookup_repository_name(
    executor: &mut impl Execute,
    repository: &str,
) -> anyhow::Result<ResolveRepositoryNameOutput> {
    let output = executor
        .execute(ResolveRepositoryNameAction::new(repository.to_owned()))
        .await
        .context("resolving repository")??;
    Ok(output)
}

/// Accept a complete repository ID directly or resolve a repository name through Nexigon
/// Hub.
pub async fn resolve_repository(
    executor: &mut impl Execute,
    repository: &str,
) -> anyhow::Result<RepositoryId> {
    if let Ok(repository_id) = repository.parse::<RepositoryId>() {
        return Ok(repository_id);
    }
    match lookup_repository_name(executor, repository).await? {
        ResolveRepositoryNameOutput::Found(id) => Ok(id),
        ResolveRepositoryNameOutput::NotFound => {
            bail!("repository {repository} not found")
        }
    }
}

/// Accept a complete package ID directly or resolve the path through Nexigon Hub.
pub async fn resolve_package(
    executor: &mut impl Execute,
    package: &str,
) -> anyhow::Result<PackageId> {
    if let Ok(package_id) = package.parse::<PackageId>() {
        return Ok(package_id);
    }
    let path: PackagePath = package.parse()?;
    let output = executor
        .execute(ResolvePackageByPathAction::new(
            path.repository.clone(),
            path.package.clone(),
        ))
        .await
        .context("resolving package")??;
    match output {
        ResolvePackageByPathOutput::Found(output) => Ok(output.package_id),
        ResolvePackageByPathOutput::NotFound => {
            bail!(
                "package {} not found in repository {}",
                path.package,
                path.repository
            )
        }
    }
}

/// Accept a complete asset ID directly or resolve the path through Nexigon Hub.
pub async fn resolve_asset(
    executor: &mut impl Execute,
    asset: &str,
) -> anyhow::Result<RepositoryAssetId> {
    if let Ok(asset_id) = asset.parse::<RepositoryAssetId>() {
        return Ok(asset_id);
    }
    let path: AssetPath = asset.parse()?;
    let output = executor
        .execute(ResolvePackageVersionAssetByPathAction::new(
            path.repository,
            path.package,
            path.tag,
            path.filename,
        ))
        .await
        .context("resolving package asset")??;
    match output {
        ResolvePackageVersionAssetByPathOutput::Found(output) => Ok(output.asset_id),
        ResolvePackageVersionAssetByPathOutput::NotFound => {
            bail!("package version asset {asset} not found")
        }
    }
}

/// Return the Hub response, including a possible `NotFound` result.
pub(crate) async fn lookup_version_path(
    executor: &mut impl Execute,
    version: &str,
) -> anyhow::Result<ResolvePackageVersionByPathOutput> {
    let path: VersionPath = version.parse()?;
    let output = executor
        .execute(ResolvePackageVersionByPathAction::new(
            path.repository,
            path.package,
            path.tag,
        ))
        .await
        .context("resolving package version")??;
    Ok(output)
}

/// Accept a complete version ID directly or resolve the path through Nexigon Hub.
pub async fn resolve_version(
    executor: &mut impl Execute,
    version: &str,
) -> anyhow::Result<PackageVersionId> {
    if let Ok(version_id) = version.parse::<PackageVersionId>() {
        return Ok(version_id);
    }
    match lookup_version_path(executor, version).await? {
        ResolvePackageVersionByPathOutput::Found(output) => Ok(output.version_id),
        ResolvePackageVersionByPathOutput::NotFound => {
            bail!("package version {version} not found")
        }
    }
}

/// Fetch the package version and its associated metadata.
pub async fn get_version_details(
    executor: &mut impl Execute,
    version_id: PackageVersionId,
) -> anyhow::Result<GetPackageVersionDetailsOutput> {
    Ok(executor
        .execute(GetPackageVersionDetailsAction::new(version_id))
        .await
        .context("getting package version details")??)
}

#[cfg(test)]
mod tests {
    use nexigon_api::Action;
    use nexigon_api::types::repositories::ResolvePackageByPathAction;
    use nexigon_api::types::repositories::ResolvePackageVersionAssetByPathAction;
    use nexigon_api::types::repositories::ResolvePackageVersionByPathAction;
    use nexigon_api::types::repositories::ResolveRepositoryNameAction;
    use nexigon_ids::Generate;
    use nexigon_ids::ids::PackageId;
    use nexigon_ids::ids::PackageVersionId;
    use nexigon_ids::ids::RepositoryAssetId;
    use nexigon_ids::ids::RepositoryId;
    use nexigon_rpc::Execute;
    use nexigon_rpc::ExecuteError;
    use nexigon_rpc::ExecutionResult;

    use super::resolve_asset;
    use super::resolve_package;
    use super::resolve_repository;
    use super::resolve_version;

    #[derive(Default)]
    struct RecordingExecutor(Vec<&'static str>);

    impl Execute for RecordingExecutor {
        async fn execute<A: Action>(&mut self, _: A) -> ExecutionResult<A::Output> {
            self.0.push(A::NAME);
            Err(ExecuteError::ReadTimeout)
        }
    }

    /// A path starting with an ID prefix must still trigger the appropriate lookup.
    #[tokio::test]
    async fn only_complete_ids_bypass_the_hub() -> anyhow::Result<()> {
        let mut hub = RecordingExecutor::default();
        let id = RepositoryId::generate();
        assert_eq!(resolve_repository(&mut hub, &id.to_string()).await?, id);
        let id = PackageId::generate();
        assert_eq!(resolve_package(&mut hub, &id.to_string()).await?, id);
        let id = PackageVersionId::generate();
        assert_eq!(resolve_version(&mut hub, &id.to_string()).await?, id);
        let id = RepositoryAssetId::generate();
        assert_eq!(resolve_asset(&mut hub, &id.to_string()).await?, id);
        assert!(hub.0.is_empty());

        resolve_repository(&mut hub, "repo_not-an-id")
            .await
            .unwrap_err();
        resolve_package(&mut hub, "pkg_not-an-id/package")
            .await
            .unwrap_err();
        resolve_version(&mut hub, "pkg_v_not-an-id/package/tag")
            .await
            .unwrap_err();
        resolve_asset(&mut hub, "repo_a_not-an-id/package/tag/nested/file")
            .await
            .unwrap_err();
        assert_eq!(
            hub.0,
            [
                ResolveRepositoryNameAction::NAME,
                ResolvePackageByPathAction::NAME,
                ResolvePackageVersionByPathAction::NAME,
                ResolvePackageVersionAssetByPathAction::NAME,
            ]
        );
        Ok(())
    }
}
