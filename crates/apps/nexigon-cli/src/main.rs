//! Nexigon CLI for authenticated, organization-scoped resource operations.

use std::io::Write;
use std::path::PathBuf;

use anyhow::Context;
use clap::Parser;
use nexigon_common::execute_repositories_cmd;
use nexigon_common::write_json;
use nexigon_ids::ids::DeviceId;
use nexigon_ids::ids::OrganizationId;
use tracing::info;

use crate::actions::ActionsCmd;
use crate::devices::DevicesCmd;
use crate::devices::HttpProxyCmd;
use crate::forward::ForwardPorts;
use crate::projects::ProjectsCmd;
use crate::session::Session;

mod actions;
pub mod config;
mod devices;
mod forward;
mod organization;
mod projects;
mod session;

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let args = Args::parse();
    let _logging_guard = si_observability::Initializer::new("NEXIGON")
        .apply(&args.logging)
        .init();
    info!("starting Nexigon CLI");

    match args.cmd {
        Cmd::Configure { local } => config::configure(local).await,
        Cmd::Auth(AuthCmd::Status) => write_json(&Session::open(args.config).await?.actor),
        Cmd::Actions(cmd) => {
            let mut session = Session::open(args.config).await?;
            actions::run(&cmd, &mut session.executor).await
        }
        Cmd::Forward { device, forward } => {
            let (session, _) = Session::scoped(args.config, args.organization).await?;
            forward::run(session.connection, session.driver, device, forward).await
        }
        Cmd::HttpProxy(cmd) => {
            let (mut session, _) = Session::scoped(args.config, args.organization).await?;
            devices::run_http_proxy_command(cmd, &mut session.executor).await
        }
        Cmd::Repositories(mut cmd) => {
            let (mut session, organization) =
                Session::scoped(args.config, args.organization).await?;
            if let nexigon_common::RepositoriesCmd::Create {
                organization: target,
                ..
            } = &mut cmd
            {
                *target = Some(organization);
            }
            execute_repositories_cmd(&cmd, &mut session.executor).await
        }
        Cmd::Projects(cmd) => {
            let (mut session, organization) =
                Session::scoped(args.config, args.organization).await?;
            projects::run(cmd, &mut session.executor, organization).await
        }
        Cmd::Devices(cmd) => {
            let (mut session, _) = Session::scoped(args.config, args.organization).await?;
            devices::run(cmd, &mut session.executor).await
        }
    }
}

/// Preserve the single-line JSON format of actions and HTTP proxy URLs.
fn write_json_line(output: &impl serde::Serialize) -> anyhow::Result<()> {
    let mut stdout = std::io::stdout().lock();
    serde_json::to_writer(&mut stdout, output).context("writing action result")?;
    writeln!(stdout).context("writing action result")
}

/// CLI arguments.
#[derive(Debug, Parser)]
#[clap(version = nexigon_version::NEXIGON_GIT_VERSION)]
pub struct Args {
    /// Logging arguments.
    #[clap(flatten)]
    logging: si_observability::clap4::LoggingArgs,
    /// Configuration file.
    #[clap(long)]
    config: Option<PathBuf>,
    /// Organization to operate in. Required with a user token for resource commands.
    #[clap(long, global = true)]
    organization: Option<OrganizationId>,
    /// Command.
    #[clap(subcommand)]
    cmd: Cmd,
}

/// CLI command.
#[derive(Debug, Parser)]
enum Cmd {
    /// Configure the CLI.
    Configure {
        /// Create a configuration file in the current directory.
        #[clap(long)]
        local: bool,
    },
    /// Inspect authentication.
    #[clap(subcommand)]
    Auth(AuthCmd),
    /// Forward command.
    Forward {
        /// Device id.
        device: DeviceId,
        /// Forward settings.
        forward: Vec<ForwardPorts>,
    },
    /// HTTP reverse proxy command.
    #[clap(subcommand)]
    HttpProxy(HttpProxyCmd),
    /// Raw actions API access.
    #[clap(subcommand)]
    Actions(ActionsCmd),
    /// Manage repositories.
    #[clap(subcommand)]
    Repositories(nexigon_common::RepositoriesCmd),
    /// Manage projects.
    #[clap(subcommand)]
    Projects(ProjectsCmd),
    /// Manage devices.
    #[clap(subcommand)]
    Devices(DevicesCmd),
}

/// Authentication inspection.
#[derive(Debug, Parser)]
enum AuthCmd {
    /// Verify the configured token and print its authenticated actor as JSON.
    Status,
}
