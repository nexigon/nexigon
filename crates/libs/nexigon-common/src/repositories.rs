//! Execute repository commands and dispatch nested resource commands.

use anyhow::Context;
use anyhow::anyhow;
use nexigon_api::types::repositories::CreateRepositoryAction;
use nexigon_api::types::repositories::DeleteAssetAction;
use nexigon_api::types::repositories::DeleteRepositoryAction;
use nexigon_api::types::repositories::GetAssetDetailsAction;
use nexigon_api::types::repositories::GetRepositoryDetailsAction;
use nexigon_api::types::repositories::GetRepositoryS3ConfigAction;
use nexigon_api::types::repositories::IssueAssetDownloadUrlAction;
use nexigon_api::types::repositories::IssueAssetUploadUrlAction;
use nexigon_api::types::repositories::QueryRepositoryAssetsAction;
use nexigon_api::types::repositories::QueryRepositoryProjectsAction;
use nexigon_api::types::repositories::RepositoryS3Config;
use nexigon_api::types::repositories::SetRepositoryDisplayNameAction;
use nexigon_api::types::repositories::SetRepositoryPathNameAction;
use nexigon_api::types::repositories::SetRepositoryS3ConfigAction;
use nexigon_api::types::repositories::SetRepositorySlugAction;
use nexigon_api::types::repositories::SetRepositoryVisibilityAction;
use nexigon_rpc::Execute;

use crate::AssetsCmd;
use crate::RepositoriesCmd;
use crate::RepositoryProjectsCmd;
use crate::RepositoryS3Cmd;
use crate::execute_and_print_json;
use crate::execute_versions_cmd;
use crate::packages::execute_packages_cmd;
use crate::repository_upload;
use crate::resolve::lookup_repository_name;
use crate::resolve_asset;
use crate::resolve_repository;
use crate::write_json;

/// Run a repository command, including nested package and version commands.
/// Creation requires the caller to supply an organization ID.
pub async fn execute_repositories_cmd(
    cmd: &RepositoriesCmd,
    executor: &mut impl Execute,
) -> anyhow::Result<()> {
    match cmd {
        RepositoriesCmd::Resolve { repository } => {
            let output = lookup_repository_name(executor, repository).await?;
            write_json(&output)?;
        }
        RepositoriesCmd::Info { repository } => {
            let repository_id = resolve_repository(executor, repository).await?;
            execute_and_print_json(
                executor,
                GetRepositoryDetailsAction::new(repository_id),
                "getting repository details",
            )
            .await?;
        }
        RepositoriesCmd::Create {
            organization,
            display_name,
            path_name,
            visibility,
        } => {
            execute_and_print_json(
                executor,
                CreateRepositoryAction::new(
                    organization.clone().ok_or_else(|| {
                        anyhow!("--organization <org-id> is required to create a repository")
                    })?,
                    display_name.clone(),
                )
                .with_path_name(path_name.clone().map(Into::into))
                .with_visibility(visibility.clone()),
                "creating repository",
            )
            .await?;
        }
        RepositoriesCmd::Delete { repository } => {
            let repository_id = resolve_repository(executor, repository).await?;
            execute_and_print_json(
                executor,
                DeleteRepositoryAction::new(repository_id),
                "deleting repository",
            )
            .await?;
        }
        RepositoriesCmd::Rename {
            repository,
            display_name,
        } => {
            let repository_id = resolve_repository(executor, repository).await?;
            execute_and_print_json(
                executor,
                SetRepositoryDisplayNameAction::new(repository_id, display_name.clone()),
                "renaming repository",
            )
            .await?;
        }
        RepositoriesCmd::SetVisibility {
            repository,
            visibility,
        } => {
            let repository_id = resolve_repository(executor, repository).await?;
            execute_and_print_json(
                executor,
                SetRepositoryVisibilityAction::new(repository_id, visibility.clone()),
                "setting repository visibility",
            )
            .await?;
        }
        RepositoriesCmd::SetPathName {
            repository,
            path_name,
        } => {
            let repository_id = resolve_repository(executor, repository).await?;
            execute_and_print_json(
                executor,
                SetRepositoryPathNameAction::new(repository_id, path_name.clone()),
                "setting repository path name",
            )
            .await?;
        }
        RepositoriesCmd::SetSlug { repository, slug } => {
            let repository_id = resolve_repository(executor, repository).await?;
            execute_and_print_json(
                executor,
                SetRepositorySlugAction::new(repository_id, slug.clone()),
                "setting repository slug",
            )
            .await?;
        }
        RepositoriesCmd::IssueUrl { asset, filename } => {
            let asset_id = resolve_asset(executor, asset).await?;
            execute_and_print_json(
                executor,
                IssueAssetDownloadUrlAction::new(asset_id)
                    .with_filename(filename.clone().map(Into::into)),
                "unable to issue asset download URL",
            )
            .await?;
        }
        RepositoriesCmd::Projects(cmd) => match cmd {
            RepositoryProjectsCmd::List { repository } => {
                let repository_id = resolve_repository(executor, repository).await?;
                execute_and_print_json(
                    executor,
                    QueryRepositoryProjectsAction::new(repository_id),
                    "querying repository projects",
                )
                .await?;
            }
        },
        RepositoriesCmd::S3(cmd) => match cmd {
            RepositoryS3Cmd::Get { repository } => {
                let repository_id = resolve_repository(executor, repository).await?;
                execute_and_print_json(
                    executor,
                    GetRepositoryS3ConfigAction::new(repository_id),
                    "getting repository S3 config",
                )
                .await?;
            }
            RepositoryS3Cmd::Set { repository, config } => {
                let repository_id = resolve_repository(executor, repository).await?;
                let config = serde_json::from_str::<RepositoryS3Config>(config)
                    .context("repository S3 config must be valid JSON")?;
                execute_and_print_json(
                    executor,
                    SetRepositoryS3ConfigAction::new(repository_id, config),
                    "setting repository S3 config",
                )
                .await?;
            }
        },
        RepositoriesCmd::Packages(cmd) => execute_packages_cmd(cmd, executor).await?,
        RepositoriesCmd::Versions(cmd) => execute_versions_cmd(cmd, executor).await?,
        RepositoriesCmd::Assets(cmd) => execute_assets(cmd, executor).await?,
    }
    Ok(())
}

async fn execute_assets(cmd: &AssetsCmd, executor: &mut impl Execute) -> anyhow::Result<()> {
    match cmd {
        AssetsCmd::List { repository } => {
            let repository_id = resolve_repository(executor, repository).await?;
            execute_and_print_json(
                executor,
                QueryRepositoryAssetsAction::new(repository_id),
                "querying repository assets",
            )
            .await?;
        }
        AssetsCmd::Info { asset } => {
            let asset_id = resolve_asset(executor, asset).await?;
            execute_and_print_json(
                executor,
                GetAssetDetailsAction::new(asset_id),
                "getting asset details",
            )
            .await?;
        }
        AssetsCmd::Upload { repository, path } => {
            let repository_id = resolve_repository(executor, repository).await?;
            let output =
                repository_upload::upload_repository_asset(executor, repository_id, path).await?;
            write_json(&output)?;
        }
        AssetsCmd::Delete { asset } => {
            let asset_id = resolve_asset(executor, asset).await?;
            execute_and_print_json(executor, DeleteAssetAction::new(asset_id), "deleting asset")
                .await?;
        }
        AssetsCmd::IssueUploadUrl { asset } => {
            let asset_id = resolve_asset(executor, asset).await?;
            execute_and_print_json(
                executor,
                IssueAssetUploadUrlAction::new(asset_id),
                "issuing asset upload URL",
            )
            .await?;
        }
    }
    Ok(())
}
