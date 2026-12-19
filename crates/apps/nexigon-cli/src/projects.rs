//! Project operations within the selected organization.

use anyhow::Context;
use clap::Parser;
use nexigon_api::types::organizations::QueryOrganizationProjectsAction;
use nexigon_api::types::projects;
use nexigon_client::Execute;
use nexigon_common::execute_and_print_json;
use nexigon_common::page_request;
use nexigon_ids::ids::DeploymentTokenId;
use nexigon_ids::ids::OrganizationId;
use nexigon_ids::ids::ProjectId;
use nexigon_ids::ids::RepositoryId;

/// Projects subcommand.
#[derive(Debug, Parser)]
pub enum ProjectsCmd {
    /// List projects.
    List,
    /// Get project details.
    Info {
        /// Project ID.
        project: ProjectId,
    },
    /// Create a project.
    Create {
        /// Project name.
        name: String,
    },
    /// Delete a project.
    Delete {
        /// Project ID.
        project: ProjectId,
    },
    /// Rename a project.
    Rename {
        /// Project ID.
        project: ProjectId,
        /// New project name.
        name: String,
    },
    /// Manage project devices.
    #[clap(subcommand)]
    Devices(ProjectDevicesCmd),
    /// Manage project repositories.
    #[clap(subcommand)]
    Repositories(ProjectRepositoriesCmd),
    /// Manage project deployment tokens.
    #[clap(subcommand)]
    Tokens(ProjectTokensCmd),
    /// Manage project OTLP config.
    #[clap(subcommand)]
    Otlp(ProjectOtlpCmd),
}

/// Project devices subcommand.
#[derive(Debug, Parser)]
pub enum ProjectDevicesCmd {
    /// List a page of the devices of a project, newest first.
    List {
        /// Project ID.
        project: ProjectId,
        /// Maximum number of devices to return.
        #[clap(long)]
        limit: Option<u32>,
        /// Cursor from a previous page's `nextCursor`.
        #[clap(long)]
        cursor: Option<String>,
    },
}

/// Project repositories subcommand.
#[derive(Debug, Parser)]
pub enum ProjectRepositoriesCmd {
    /// List repositories linked to a project.
    List {
        /// Project ID.
        project: ProjectId,
    },
    /// Link a repository to a project.
    Link {
        /// Project ID.
        project: ProjectId,
        /// Repository ID.
        repository: RepositoryId,
    },
    /// Unlink a repository from a project.
    Unlink {
        /// Project ID.
        project: ProjectId,
        /// Repository ID.
        repository: RepositoryId,
    },
}

/// Project deployment tokens subcommand.
#[derive(Debug, Parser)]
pub enum ProjectTokensCmd {
    /// List deployment tokens of a project.
    List {
        /// Project ID.
        project: ProjectId,
    },
    /// Create a deployment token.
    Create {
        /// Project ID.
        project: ProjectId,
        /// Token name.
        name: String,
        /// Automatically accept new devices.
        #[clap(long)]
        auto_accept: Option<bool>,
    },
    /// Delete a deployment token.
    Delete {
        /// Deployment token ID.
        token: DeploymentTokenId,
    },
    /// Set deployment token flags.
    SetFlags {
        /// Deployment token ID.
        token: DeploymentTokenId,
        /// Automatically accept new devices.
        #[clap(long, action = clap::ArgAction::Set)]
        auto_accept: bool,
    },
}

/// Project OTLP subcommand.
#[derive(Debug, Parser)]
pub enum ProjectOtlpCmd {
    /// Get OTLP config.
    Get {
        /// Project ID.
        project: ProjectId,
    },
    /// Set OTLP config from a JSON object.
    Set {
        /// Project ID.
        project: ProjectId,
        /// OTLP config JSON.
        config: String,
    },
}

pub(crate) async fn run(
    cmd: ProjectsCmd,
    executor: &mut impl Execute,
    organization: OrganizationId,
) -> anyhow::Result<()> {
    match cmd {
        ProjectsCmd::List => {
            execute_and_print_json(
                executor,
                QueryOrganizationProjectsAction::new(organization),
                "querying projects",
            )
            .await
        }
        ProjectsCmd::Info { project } => {
            execute_and_print_json(
                executor,
                projects::GetProjectDetailsAction::new(project),
                "getting project details",
            )
            .await
        }
        ProjectsCmd::Create { name } => {
            execute_and_print_json(
                executor,
                projects::CreateProjectAction::new(organization, name),
                "creating project",
            )
            .await
        }
        ProjectsCmd::Delete { project } => {
            execute_and_print_json(
                executor,
                projects::DeleteProjectAction::new(project),
                "deleting project",
            )
            .await
        }
        ProjectsCmd::Rename { project, name } => {
            execute_and_print_json(
                executor,
                projects::SetProjectNameAction::new(project, name),
                "renaming project",
            )
            .await
        }
        ProjectsCmd::Devices(cmd) => match cmd {
            ProjectDevicesCmd::List {
                project,
                limit,
                cursor,
            } => {
                execute_and_print_json(
                    executor,
                    projects::QueryProjectDevicesAction::new(project)
                        .with_page(Some(page_request(limit, cursor.as_deref()))),
                    "querying project devices",
                )
                .await
            }
        },
        ProjectsCmd::Repositories(cmd) => match cmd {
            ProjectRepositoriesCmd::List { project } => {
                execute_and_print_json(
                    executor,
                    projects::QueryProjectRepositoriesAction::new(project),
                    "querying project repositories",
                )
                .await
            }
            ProjectRepositoriesCmd::Link {
                project,
                repository,
            } => {
                execute_and_print_json(
                    executor,
                    projects::AddProjectRepositoryAction::new(project, repository),
                    "linking project repository",
                )
                .await
            }
            ProjectRepositoriesCmd::Unlink {
                project,
                repository,
            } => {
                execute_and_print_json(
                    executor,
                    projects::RemoveProjectRepositoryAction::new(project, repository),
                    "unlinking project repository",
                )
                .await
            }
        },
        ProjectsCmd::Tokens(cmd) => tokens(cmd, executor).await,
        ProjectsCmd::Otlp(cmd) => match cmd {
            ProjectOtlpCmd::Get { project } => {
                execute_and_print_json(
                    executor,
                    projects::GetProjectOtlpConfigAction::new(project),
                    "getting project OTLP config",
                )
                .await
            }
            ProjectOtlpCmd::Set { project, config } => {
                let config = serde_json::from_str::<projects::ProjectOtlpConfig>(&config)
                    .context("project OTLP config must be valid JSON")?;
                execute_and_print_json(
                    executor,
                    projects::SetProjectOtlpConfigAction::new(project, config),
                    "setting project OTLP config",
                )
                .await
            }
        },
    }
}

async fn tokens(cmd: ProjectTokensCmd, executor: &mut impl Execute) -> anyhow::Result<()> {
    match cmd {
        ProjectTokensCmd::List { project } => {
            execute_and_print_json(
                executor,
                projects::QueryProjectDeploymentTokensAction::new(project),
                "querying deployment tokens",
            )
            .await
        }
        ProjectTokensCmd::Create {
            project,
            name,
            auto_accept,
        } => {
            execute_and_print_json(
                executor,
                projects::CreateDeploymentTokenAction::new(project, name)
                    .with_flags(deployment_token_flags(auto_accept)),
                "creating deployment token",
            )
            .await
        }
        ProjectTokensCmd::Delete { token } => {
            execute_and_print_json(
                executor,
                projects::DeleteDeploymentTokenAction::new(token),
                "deleting deployment token",
            )
            .await
        }
        ProjectTokensCmd::SetFlags { token, auto_accept } => {
            let flags = projects::DeploymentTokenFlags::new().with_auto_accept(Some(auto_accept));
            execute_and_print_json(
                executor,
                projects::SetDeploymentTokenFlagsAction::new(token, flags),
                "setting deployment token flags",
            )
            .await
        }
    }
}

fn deployment_token_flags(auto_accept: Option<bool>) -> Option<projects::DeploymentTokenFlags> {
    auto_accept.map(|auto_accept| {
        projects::DeploymentTokenFlags::new().with_auto_accept(Some(auto_accept))
    })
}
