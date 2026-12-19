//! Manage packages, including their assets, versions and tags.

use nexigon_api::types::repositories::AddPackageAssetAction;
use nexigon_api::types::repositories::CreatePackageAction;
use nexigon_api::types::repositories::DeletePackageAction;
use nexigon_api::types::repositories::GetPackageDetailsAction;
use nexigon_api::types::repositories::PackageTagFilter;
use nexigon_api::types::repositories::PackageVersionFilter;
use nexigon_api::types::repositories::PackageVersionRetention;
use nexigon_api::types::repositories::QueryPackageTagsAction;
use nexigon_api::types::repositories::QueryPackageVersionsAction;
use nexigon_api::types::repositories::QueryRepositoryPackagesAction;
use nexigon_api::types::repositories::RemovePackageAssetAction;
use nexigon_api::types::repositories::SetPackageAssetMetadataAction;
use nexigon_api::types::repositories::SetPackageKindAction;
use nexigon_api::types::repositories::SetPackageMetadataAction;
use nexigon_api::types::repositories::SetPackageNameAction;
use nexigon_api::types::repositories::SetPackageVersionRetentionAction;
use nexigon_rpc::Execute;

use crate::PackageAssetsCmd;
use crate::PackageTagsCmd;
use crate::PackageVersionsCmd;
use crate::PackagesCmd;
use crate::execute_and_print_json;
use crate::metadata_map;
use crate::page_request;
use crate::resolve_package;
use crate::resolve_repository;

pub(crate) async fn execute_packages_cmd(
    cmd: &PackagesCmd,
    executor: &mut impl Execute,
) -> anyhow::Result<()> {
    match cmd {
        PackagesCmd::SetRetention {
            package,
            max_versions,
            max_age_days,
            disable,
        } => {
            let package_id = resolve_package(executor, package).await?;
            execute_and_print_json(
                executor,
                SetPackageVersionRetentionAction::new(
                    package_id,
                    PackageVersionRetention::new(!disable)
                        .with_max_versions(*max_versions)
                        .with_max_age_days(*max_age_days),
                ),
                "setting package version retention",
            )
            .await?;
        }

        PackagesCmd::List { repository } => {
            let repository_id = resolve_repository(executor, repository).await?;
            execute_and_print_json(
                executor,
                QueryRepositoryPackagesAction::new(repository_id),
                "querying repository packages",
            )
            .await?;
        }
        PackagesCmd::Info { package } => {
            let package_id = resolve_package(executor, package).await?;
            execute_and_print_json(
                executor,
                GetPackageDetailsAction::new(package_id),
                "getting package details",
            )
            .await?;
        }
        PackagesCmd::Create {
            repository,
            name,
            kind,
            metadata,
        } => {
            let repository_id = resolve_repository(executor, repository).await?;
            let metadata = metadata.as_ref().map(metadata_map).transpose()?;
            execute_and_print_json(
                executor,
                CreatePackageAction::new(repository_id.clone(), name.to_owned())
                    .with_kind(kind.clone().map(Into::into))
                    .with_metadata(metadata),
                "creating package",
            )
            .await?;
        }
        PackagesCmd::Delete { package } => {
            let package_id = resolve_package(executor, package).await?;
            execute_and_print_json(
                executor,
                DeletePackageAction::new(package_id.clone()),
                "deleting package",
            )
            .await?;
        }
        PackagesCmd::Rename { package, name } => {
            let package_id = resolve_package(executor, package).await?;
            execute_and_print_json(
                executor,
                SetPackageNameAction::new(package_id, name.clone()),
                "renaming package",
            )
            .await?;
        }
        PackagesCmd::SetKind { package, kind } => {
            let package_id = resolve_package(executor, package).await?;
            execute_and_print_json(
                executor,
                SetPackageKindAction::new(package_id).with_kind(kind.clone().map(Into::into)),
                "setting package kind",
            )
            .await?;
        }
        PackagesCmd::SetMetadata { package, metadata } => {
            let package_id = resolve_package(executor, package).await?;
            execute_and_print_json(
                executor,
                SetPackageMetadataAction::new(package_id, metadata_map(metadata)?),
                "setting package metadata",
            )
            .await?;
        }
        PackagesCmd::Assets(cmd) => execute_assets(cmd, executor).await?,
        PackagesCmd::Versions(cmd) => match cmd {
            PackageVersionsCmd::List {
                package,
                search,
                limit,
                cursor,
            } => {
                let package_id = resolve_package(executor, package).await?;
                execute_and_print_json(
                    executor,
                    QueryPackageVersionsAction::new(package_id)
                        .with_filter(search.clone().map(|search| {
                            PackageVersionFilter::new().with_search(Some(search.into()))
                        }))
                        .with_page(Some(page_request(*limit, cursor.as_deref()))),
                    "querying package versions",
                )
                .await?;
            }
        },
        PackagesCmd::Tags(cmd) => {
            match cmd {
                PackageTagsCmd::List {
                    package,
                    search,
                    limit,
                    cursor,
                } => {
                    let package_id = resolve_package(executor, package).await?;
                    execute_and_print_json(
                        executor,
                        QueryPackageTagsAction::new(package_id)
                            .with_filter(search.clone().map(|search| {
                                PackageTagFilter::new().with_search(Some(search.into()))
                            }))
                            .with_page(Some(page_request(*limit, cursor.as_deref()))),
                        "querying package tags",
                    )
                    .await?;
                }
            }
        }
    }
    Ok(())
}

async fn execute_assets(cmd: &PackageAssetsCmd, executor: &mut impl Execute) -> anyhow::Result<()> {
    match cmd {
        PackageAssetsCmd::Add {
            package,
            asset_id,
            filename,
            metadata,
        } => {
            let package_id = resolve_package(executor, package).await?;
            let metadata = metadata.as_ref().map(metadata_map).transpose()?;
            execute_and_print_json(
                executor,
                AddPackageAssetAction::new(package_id, asset_id.clone(), filename.clone())
                    .with_metadata(metadata),
                "adding package asset",
            )
            .await?;
        }
        PackageAssetsCmd::Remove { package, filename } => {
            let package_id = resolve_package(executor, package).await?;
            execute_and_print_json(
                executor,
                RemovePackageAssetAction::new(package_id, filename.clone()),
                "removing package asset",
            )
            .await?;
        }
        PackageAssetsCmd::SetMetadata {
            package,
            filename,
            metadata,
        } => {
            let package_id = resolve_package(executor, package).await?;
            execute_and_print_json(
                executor,
                SetPackageAssetMetadataAction::new(
                    package_id,
                    filename.clone(),
                    metadata_map(metadata)?,
                ),
                "setting package asset metadata",
            )
            .await?;
        }
    }
    Ok(())
}
