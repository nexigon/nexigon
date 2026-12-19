//! Manage versions and their assets, release status and deletion schedule.

use anyhow::Context;
use nexigon_api::types::repositories::AddPackageVersionAssetAction;
use nexigon_api::types::repositories::CreatePackageVersionAction;
use nexigon_api::types::repositories::DeletePackageVersionAction;
use nexigon_api::types::repositories::RemovePackageVersionAssetAction;
use nexigon_api::types::repositories::RemoveTagItem;
use nexigon_api::types::repositories::SealPackageVersionAction;
use nexigon_api::types::repositories::SetPackageVersionAssetMetadataAction;
use nexigon_api::types::repositories::SetPackageVersionBaseAction;
use nexigon_api::types::repositories::SetPackageVersionDeletionScheduleAction;
use nexigon_api::types::repositories::SetPackageVersionMetadataAction;
use nexigon_api::types::repositories::SetPackageVersionNameAction;
use nexigon_api::types::repositories::SetPackageVersionReleaseAction;
use nexigon_api::types::repositories::TagPackageVersionAction;
use nexigon_api::types::repositories::UntagPackageVersionAction;
use nexigon_ids::ids::PackageVersionId;
use nexigon_rpc::Execute;

use crate::VersionAssetsCmd;
use crate::VersionsCmd;
use crate::execute_and_print_json;
use crate::get_version_details;
use crate::metadata_map;
use crate::resolve::lookup_version_path;
use crate::resolve_package;
use crate::resolve_version;
use crate::write_json;

/// Run a version command, resolving paths through the supplied executor.
pub async fn execute_versions_cmd(
    cmd: &VersionsCmd,
    executor: &mut impl Execute,
) -> anyhow::Result<()> {
    match cmd {
        VersionsCmd::Seal { version } => {
            let version_id = resolve_version(executor, version).await?;
            execute_and_print_json(
                executor,
                SealPackageVersionAction::new(version_id),
                "setting package version protection",
            )
            .await?;
        }
        VersionsCmd::MarkRelease { version } => {
            set_version_release(executor, version, true).await?;
        }
        VersionsCmd::UnmarkRelease { version } => {
            set_version_release(executor, version, false).await?;
        }

        VersionsCmd::Resolve { version } => {
            let output = lookup_version_path(executor, version).await?;
            write_json(&output)?;
        }
        VersionsCmd::Info { version } => {
            let version_id = resolve_version(executor, version).await?;
            let output = get_version_details(executor, version_id).await?;
            write_json(&output)?;
        }
        VersionsCmd::Create {
            package,
            name,
            delete_at,
            delete_after,
            tags,
            metadata,
            base,
        } => {
            let package_id = resolve_package(executor, package).await?;
            let metadata = metadata.as_ref().map(metadata_map).transpose()?;
            let base_version_id = resolve_base(executor, base.as_deref()).await?;
            execute_and_print_json(
                executor,
                CreatePackageVersionAction::new(package_id.clone())
                    .with_delete_at(deletion_deadline(*delete_at, *delete_after)?.map(Into::into))
                    .with_name(name.clone().map(Into::into))
                    .with_tags(Some(tags.iter().map(|tag| tag.0.clone()).collect()))
                    .with_metadata(metadata)
                    .with_base_version_id(base_version_id),
                "creating package version",
            )
            .await?;
        }
        VersionsCmd::SetBase { version, base, .. } => {
            let version_id = resolve_version(executor, version).await?;
            let base_version_id = resolve_base(executor, base.as_deref()).await?;
            execute_and_print_json(
                executor,
                SetPackageVersionBaseAction::new(version_id).with_base_version_id(base_version_id),
                "setting package version base",
            )
            .await?;
        }
        VersionsCmd::Delete { version } => {
            let version_id = resolve_version(executor, version).await?;
            execute_and_print_json(
                executor,
                DeletePackageVersionAction::new(version_id.clone()),
                "deleting package version",
            )
            .await?;
        }
        VersionsCmd::ScheduleDeletion {
            version,
            at,
            delete_after,
            ..
        } => {
            let version_id = resolve_version(executor, version).await?;
            execute_and_print_json(
                executor,
                SetPackageVersionDeletionScheduleAction::new(version_id)
                    .with_delete_at(deletion_deadline(*at, *delete_after)?.map(Into::into)),
                "setting package version deletion schedule",
            )
            .await?;
        }
        VersionsCmd::Rename { version, name } => {
            let version_id = resolve_version(executor, version).await?;
            execute_and_print_json(
                executor,
                SetPackageVersionNameAction::new(version_id.clone())
                    .with_name(name.clone().map(Into::into)),
                "renaming package version",
            )
            .await?;
        }
        VersionsCmd::SetMetadata { version, metadata } => {
            let version_id = resolve_version(executor, version).await?;
            execute_and_print_json(
                executor,
                SetPackageVersionMetadataAction::new(version_id.clone(), metadata_map(metadata)?),
                "setting package version metadata",
            )
            .await?;
        }
        VersionsCmd::Tag { version, tags } => {
            let version_id = resolve_version(executor, version).await?;
            execute_and_print_json(
                executor,
                TagPackageVersionAction::new(
                    version_id.clone(),
                    tags.iter().map(|tag| tag.0.clone()).collect(),
                ),
                "adding package version tags",
            )
            .await?;
        }
        VersionsCmd::Untag { version, tags } => {
            let version_id = resolve_version(executor, version).await?;
            execute_and_print_json(
                executor,
                UntagPackageVersionAction::new(
                    version_id.clone(),
                    tags.iter().cloned().map(RemoveTagItem::new).collect(),
                ),
                "removing package version tags",
            )
            .await?;
        }
        VersionsCmd::Assets(cmd) => execute_assets(cmd, executor).await?,
    }
    Ok(())
}

/// Mark a version as a release or remove its release mark.
async fn set_version_release(
    executor: &mut impl Execute,
    version: &str,
    release: bool,
) -> anyhow::Result<()> {
    let version_id = resolve_version(executor, version).await?;
    execute_and_print_json(
        executor,
        SetPackageVersionReleaseAction::new(version_id, release),
        "setting package version release status",
    )
    .await?;
    Ok(())
}

async fn resolve_base(
    executor: &mut impl Execute,
    base: Option<&str>,
) -> anyhow::Result<Option<PackageVersionId>> {
    match base {
        Some(base) => Ok(Some(resolve_version(executor, base).await?)),
        None => Ok(None),
    }
}

/// Resolve a relative deadline immediately before submitting the mutation.
fn deletion_deadline(
    at: Option<jiff::Timestamp>,
    after: Option<jiff::SignedDuration>,
) -> anyhow::Result<Option<jiff::Timestamp>> {
    match after {
        Some(duration) => jiff::Timestamp::now()
            .checked_add(duration)
            .map(Some)
            .context("deletion deadline is out of range"),
        None => Ok(at),
    }
}

async fn execute_assets(cmd: &VersionAssetsCmd, executor: &mut impl Execute) -> anyhow::Result<()> {
    match cmd {
        VersionAssetsCmd::Add {
            version,
            asset_id,
            filename,
            metadata,
        } => {
            let version_id = resolve_version(executor, version).await?;
            let metadata = metadata.as_ref().map(metadata_map).transpose()?;
            execute_and_print_json(
                executor,
                AddPackageVersionAssetAction::new(
                    version_id.clone(),
                    asset_id.clone(),
                    filename.to_owned(),
                )
                .with_metadata(metadata),
                "add package version asset",
            )
            .await?;
        }
        VersionAssetsCmd::Remove { version, filename } => {
            let version_id = resolve_version(executor, version).await?;
            execute_and_print_json(
                executor,
                RemovePackageVersionAssetAction::new(version_id.clone(), filename.clone()),
                "remove package version asset",
            )
            .await?;
        }
        VersionAssetsCmd::SetMetadata {
            version,
            filename,
            metadata,
        } => {
            let version_id = resolve_version(executor, version).await?;
            execute_and_print_json(
                executor,
                SetPackageVersionAssetMetadataAction::new(
                    version_id.clone(),
                    filename.clone(),
                    metadata_map(metadata)?,
                ),
                "setting package version asset metadata",
            )
            .await?;
        }
    }
    Ok(())
}
