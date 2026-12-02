//! Consoles in containers.
//!
//! Nexigon Hub opens a console with a channel to the endpoint
//! `docker-exec/<container>[@<user>]/<command>`, where the user and command are
//! optional. The command defaults to `/bin/sh` and is split at whitespace, and
//! the user defaults to the container's user. The agent creates an exec instance with a
//! terminal in the container through the engine's API and relays it over the channel with
//! the framing of remote terminals, so that Nexigon Hub serves consoles like
//! terminals. Failures before the console starts are written to the terminal.

use std::sync::Arc;
use std::time::Duration;

use anyhow::Context;
use nexigon_agent_protocol::HubTerminalFrame;
use nexigon_agent_protocol::read_hub_terminal_frame;
use nexigon_agent_protocol::write_terminal_data;
use nexigon_agent_protocol::write_terminal_exit;
use tokio::io::AsyncReadExt;
use tokio::io::AsyncWriteExt;
use tokio_util::sync::CancellationToken;
use tracing::debug;
use tracing::info;
use tracing::warn;

use super::Docker;

/// Prefix of the channel endpoint of consoles.
pub(crate) const ENDPOINT_PREFIX: &str = "docker-exec/";
/// Command that a console runs by default.
const DEFAULT_COMMAND: &str = "/bin/sh";
/// Exit code reported when the console could not start or its code is unknown.
const FAILURE_EXIT_CODE: i32 = 1;
/// Size of the buffer for output of the console.
const OUTPUT_BUFFER_LEN: usize = 8 * 1024;
/// Number of times the exit code of a console is requested.
const EXIT_CODE_ATTEMPTS: usize = 10;
/// Delay between requests of the exit code of a console.
const EXIT_CODE_DELAY: Duration = Duration::from_millis(100);

/// Container and command of a console.
#[derive(Debug, PartialEq, Eq)]
pub(crate) struct ExecRequest {
    container: String,
    user: Option<String>,
    command: Vec<String>,
}

impl ExecRequest {
    /// Parse the part of a channel endpoint after [`ENDPOINT_PREFIX`].
    pub(crate) fn parse(target: &str) -> Result<Self, String> {
        let (container, command) = target.split_once('/').unwrap_or((target, ""));
        let (container, user) = match container.split_once('@') {
            Some((container, user)) => (container, Some(user)),
            None => (container, None),
        };
        let container =
            super::commands::check_container(container).map_err(|error| error.to_string())?;
        let user = user
            .map(|user| {
                let valid = !user.is_empty()
                    && user.chars().all(|char| {
                        char.is_ascii_alphanumeric() || matches!(char, '_' | '-' | '.' | ':')
                    });
                valid
                    .then(|| user.to_owned())
                    .ok_or_else(|| format!("invalid user {user:?}"))
            })
            .transpose()?;
        let command = match command
            .split_whitespace()
            .map(str::to_owned)
            .collect::<Vec<_>>()
        {
            command if command.is_empty() => vec![DEFAULT_COMMAND.to_owned()],
            command => command,
        };
        Ok(Self {
            container,
            user,
            command,
        })
    }
}

/// Serve a console over a channel until its command exits, Nexigon Hub closes
/// the channel, or `cancellation` signals that the agent stops.
pub(crate) async fn handle_exec_session(
    channel: nexigon_multiplex::Channel,
    docker: Arc<Docker>,
    request: ExecRequest,
    cancellation: CancellationToken,
) -> anyhow::Result<()> {
    let (mut chan_writer, mut chan_reader) = channel.split();
    info!(container = request.container, command = ?request.command, "starting console");
    let started = async {
        let exec = docker
            .engine
            .create_exec(
                &request.container,
                request.user.as_deref(),
                &request.command,
            )
            .await?;
        let connection = docker.engine.start_exec(&exec).await?;
        anyhow::Ok((exec, connection))
    };
    let (exec, connection) = match started.await {
        Ok(started) => started,
        Err(error) => {
            let message = format!("Failed to start the console: {error:#}\r\n");
            write_terminal_data(&mut chan_writer, message.as_bytes())
                .await
                .ok();
            write_terminal_exit(&mut chan_writer, FAILURE_EXIT_CODE)
                .await
                .ok();
            chan_writer.shutdown().await.ok();
            return Ok(());
        }
    };
    let (mut exec_reader, mut exec_writer) = tokio::io::split(connection);

    let input = async {
        loop {
            match read_hub_terminal_frame(&mut chan_reader).await {
                Ok(HubTerminalFrame::Data(data)) => exec_writer
                    .write_all(&data)
                    .await
                    .context("failed to write to the console")?,
                Ok(HubTerminalFrame::Resize { cols, rows }) => {
                    if let Err(error) = docker.engine.resize_exec(&exec, cols, rows).await {
                        debug!(error = format!("{error:#}"), "failed to resize the console");
                    }
                }
                Err(error) => {
                    debug!(?error, "console channel closed");
                    return anyhow::Ok(());
                }
            }
        }
    };
    let output = async {
        let mut buffer = vec![0; OUTPUT_BUFFER_LEN];
        loop {
            let read = exec_reader
                .read(&mut buffer)
                .await
                .context("failed to read from the console")?;
            if read == 0 {
                return anyhow::Ok(());
            }
            write_terminal_data(&mut chan_writer, &buffer[..read])
                .await
                .context("failed to write to the console channel")?;
        }
    };
    let exited = tokio::select! {
        result = output => {
            if let Err(error) = result {
                warn!(error = format!("{error:#}"), "console output failed");
            }
            true
        }
        result = input => {
            if let Err(error) = result {
                warn!(error = format!("{error:#}"), "console input failed");
            }
            false
        }
        () = cancellation.cancelled() => false,
    };
    // Closing the connection hangs up the console's terminal, which ends its
    // command if Nexigon Hub closed the channel first.
    if exited {
        let code = exit_code(&docker, &exec).await;
        info!(container = request.container, code, "console exited");
        write_terminal_exit(&mut chan_writer, code).await.ok();
    }
    chan_writer.shutdown().await.ok();
    Ok(())
}

/// Exit code of a console's command, which the engine reports shortly after the
/// console's output ends.
async fn exit_code(docker: &Docker, exec: &str) -> i32 {
    for _ in 0..EXIT_CODE_ATTEMPTS {
        match docker.engine.inspect_exec(exec).await {
            Ok(inspect) if !inspect.running => {
                return inspect.exit_code.unwrap_or(FAILURE_EXIT_CODE);
            }
            Ok(_) => tokio::time::sleep(EXIT_CODE_DELAY).await,
            Err(error) => {
                debug!(
                    error = format!("{error:#}"),
                    "failed to inspect the console"
                );
                break;
            }
        }
    }
    FAILURE_EXIT_CODE
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Endpoints name a container and optionally a user and a command, which
    /// defaults to a shell.
    #[test]
    fn endpoints_are_parsed() {
        assert_eq!(
            ExecRequest::parse("web").unwrap(),
            ExecRequest {
                container: "web".to_owned(),
                user: None,
                command: vec![DEFAULT_COMMAND.to_owned()],
            }
        );
        assert_eq!(
            ExecRequest::parse("web@1000:1000//bin/bash -l").unwrap(),
            ExecRequest {
                container: "web".to_owned(),
                user: Some("1000:1000".to_owned()),
                command: vec!["/bin/bash".to_owned(), "-l".to_owned()],
            }
        );
        assert!(ExecRequest::parse("../etc").is_err());
        assert!(ExecRequest::parse("web@").is_err());
        assert!(ExecRequest::parse("web@a b").is_err());
    }
}
