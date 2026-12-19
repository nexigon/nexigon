//! Run external commands, stream their output and reap the child on cancellation.

use anyhow::Context;
use nexigon_agent_protocol::MAX_COMMAND_OUTPUT_LINE_LEN;
use nexigon_api::types::devices::DeviceCommandDeviceFrame;
use nexigon_api::types::devices::DeviceCommandDoneData;
use nexigon_api::types::devices::DeviceCommandInvokeData;
use nexigon_api::types::devices::DeviceCommandLogData;
use tokio::io::AsyncWriteExt;
use tokio_util::sync::CancellationToken;
use tracing::debug;
use tracing::warn;

use super::CommandFrameWriter;
use super::CommandItemSink;
use super::LoadedCommand;
use super::bounded_command_timeout;
use super::command_done;
use super::failed_command;
use super::output::CommandOutputBudget;
use super::output::StderrRingBuffer;
use super::output::read_bounded_line;
use super::schema::CompiledCommandSchema;
use crate::config::commands::CommandStdoutLine;

const STDERR_TAIL_MAX_BYTES: usize = 8192;

/// Execute an external (TOML-defined, subprocess-based) command.
pub(crate) async fn execute_external_command(
    command: &LoadedCommand,
    request: &DeviceCommandInvokeData,
    frame_writer: Option<&CommandFrameWriter<'_>>,
    cancellation: &CancellationToken,
) -> anyhow::Result<DeviceCommandDoneData> {
    let started = std::time::Instant::now();

    if let Some(schema) = &command.input_schema
        && let Err(error) = schema.validate(&request.input.clone().into()).await
    {
        return Ok(failed_command(&format!(
            "command input does not satisfy its declared schema: {error}"
        )));
    }

    if cancellation.is_cancelled() {
        anyhow::bail!("command execution cancelled");
    }

    let command_def = &command.definition;
    let mut process = tokio::process::Command::new(&command.executable);
    process
        .args(&command_def.exec.handler[1..])
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .kill_on_drop(true);
    // Signal the entire group on cancellation. Only the direct child is reaped here.
    #[cfg(unix)]
    process.process_group(0);
    let mut child = process.spawn().with_context(|| {
        format!(
            "failed to spawn command executable {}",
            command.executable.display()
        )
    })?;
    let process_group = child.id().and_then(|id| i32::try_from(id).ok());

    let log_writer = frame_writer.filter(|_| request.stream_log == Some(true));
    let item_sink =
        CommandItemSink::for_invocation(frame_writer, request, command_def.stream.is_some());
    let child_stdin = child.stdin.take().expect("stdin was configured as piped");
    let child_stdout = child.stdout.take().expect("stdout was configured as piped");
    let child_stderr = child.stderr.take().expect("stderr was configured as piped");

    let budget = CommandOutputBudget::new();
    let mut tail = StderrRingBuffer::new(STDERR_TAIL_MAX_BYTES);
    // The timer covers subprocess I/O and exit, including streamed output.
    // Input validation and process cleanup happen outside this interval.
    let timeout = bounded_command_timeout(
        request.timeout_secs.map(u64::from),
        command_def.exec.timeout,
    );
    let timeout_secs = timeout.as_secs();

    let io_and_wait = async {
        let (_, last_output, _) = tokio::try_join!(
            write_stdin(child_stdin, request),
            read_stdout(
                child_stdout,
                &budget,
                command.item_schema.as_ref(),
                item_sink
            ),
            read_stderr(child_stderr, &budget, &mut tail, log_writer),
        )?;
        let status = child.wait().await.context("failed to wait for command")?;
        Ok::<_, anyhow::Error>((status, last_output))
    };

    let execution = tokio::select! {
        biased;
        () = cancellation.cancelled() => CommandExecution::Cancelled,
        result = io_and_wait => match result {
            Ok((status, output)) => CommandExecution::Completed(status, output),
            Err(error) => CommandExecution::Failed(error),
        },
        () = tokio::time::sleep(timeout) => CommandExecution::TimedOut,
    };

    // The leader may exit while background descendants keep running.
    let cleanup = if matches!(execution, CommandExecution::Completed(..)) {
        kill_command_process_group(process_group).map(|_| ())
    } else {
        terminate_command_child(&mut child, process_group).await
    };
    // Reporting a completed command as failed could cause its side effects to be retried.
    if let Err(error) = cleanup {
        warn!(%error, "command process cleanup failed");
    }

    let elapsed = started.elapsed();
    let log_tail = tail.lines();
    let result = match execution {
        CommandExecution::Completed(status, output) if status.success() => {
            let value = output.as_ref().unwrap_or(&serde_json::Value::Null);
            if let Some(schema) = &command.output_schema
                && let Err(error) = schema.validate(value).await
            {
                Err(format!(
                    "command output does not satisfy its declared schema: {error}"
                ))
            } else {
                Ok(output)
            }
        }
        CommandExecution::Completed(status, _) => {
            Err(format!("command exited with status {status}"))
        }
        CommandExecution::Cancelled => anyhow::bail!("command execution cancelled"),
        CommandExecution::Failed(error) => {
            debug!(?error, "command output handling failed");
            Err(format!("command output handling failed: {error:#}"))
        }
        CommandExecution::TimedOut => {
            debug!(timeout_secs, "device command timed out");
            Err(format!("command timed out after {timeout_secs}s"))
        }
    };
    Ok(command_done(result, log_tail, elapsed))
}

enum CommandExecution {
    Completed(std::process::ExitStatus, Option<serde_json::Value>),
    Failed(anyhow::Error),
    TimedOut,
    Cancelled,
}

async fn write_stdin(
    mut child_stdin: tokio::process::ChildStdin,
    request: &DeviceCommandInvokeData,
) -> anyhow::Result<()> {
    if !request.input.is_null() {
        let mut line =
            serde_json::to_vec(&request.input).context("failed to serialize command input")?;
        line.push(b'\n');
        if let Err(error) = child_stdin.write_all(&line).await
            && error.kind() != std::io::ErrorKind::BrokenPipe
        {
            return Err(error).context("failed to write command input");
        }
    }
    Ok(())
}

async fn read_stderr(
    stderr: tokio::process::ChildStderr,
    budget: &CommandOutputBudget,
    tail: &mut StderrRingBuffer,
    log_writer: Option<&CommandFrameWriter<'_>>,
) -> anyhow::Result<()> {
    let mut stderr_reader = tokio::io::BufReader::new(stderr);

    while let Some(line) =
        read_bounded_line(&mut stderr_reader, budget, MAX_COMMAND_OUTPUT_LINE_LEN).await?
    {
        tail.push(&line);
        if let Some(log_writer) = log_writer {
            let log_frame = DeviceCommandDeviceFrame::Log(DeviceCommandLogData {
                lines: vec![String::from_utf8_lossy(&line).into_owned().into()].into(),
            });
            log_writer
                .send(log_frame)
                .await
                .context("failed to stream command log frame")?;
        }
    }
    Ok(())
}

async fn read_stdout(
    stdout: tokio::process::ChildStdout,
    budget: &CommandOutputBudget,
    item_schema: Option<&CompiledCommandSchema>,
    item_sink: Option<CommandItemSink<'_, '_>>,
) -> anyhow::Result<Option<serde_json::Value>> {
    let mut stdout_reader = tokio::io::BufReader::new(stdout);

    let mut last_output = None;
    while let Some(line) =
        read_bounded_line(&mut stdout_reader, budget, MAX_COMMAND_OUTPUT_LINE_LEN).await?
    {
        let trimmed = line.trim_ascii();
        if trimmed.is_empty() {
            continue;
        }
        match serde_json::from_slice::<CommandStdoutLine>(trimmed) {
            Ok(CommandStdoutLine::Output(output)) => last_output = Some(output.data.into()),
            Ok(CommandStdoutLine::Item(item)) => {
                if let Some(item_sink) = &item_sink {
                    let value = item.data.into();
                    if let Some(schema) = item_schema {
                        schema
                            .validate(&value)
                            .await
                            .context("stream item does not satisfy its declared schema")?;
                    }
                    item_sink.send(value).await.map_err(anyhow::Error::msg)?;
                }
            }
            Err(_) => {
                // Older handlers may mix diagnostics or incomplete frames with valid output.
                debug!("ignoring unrecognized command stdout line");
            }
        }
    }
    Ok(last_output)
}

/// Always wait for the direct child, even if signalling its group failed.
async fn terminate_command_child(
    child: &mut tokio::process::Child,
    process_group: Option<i32>,
) -> std::io::Result<()> {
    let group = kill_command_process_group(process_group);
    if !matches!(group, Ok(true))
        && let Err(error) = child.start_kill()
    {
        warn!(%error, "failed to signal command child");
    }
    child.wait().await?;
    group.map(|_| ())
}

/// Return whether a signal was sent. The group may have already exited.
#[cfg(unix)]
pub(crate) fn kill_command_process_group(process_group: Option<i32>) -> std::io::Result<bool> {
    let Some(group) = process_group else {
        return Ok(false);
    };
    match nix::sys::signal::killpg(
        nix::unistd::Pid::from_raw(group),
        nix::sys::signal::Signal::SIGKILL,
    ) {
        Ok(()) => Ok(true),
        Err(nix::errno::Errno::ESRCH) => Ok(false),
        Err(error) => Err(error.into()),
    }
}

#[cfg(not(unix))]
pub(crate) fn kill_command_process_group(_process_group: Option<i32>) -> std::io::Result<bool> {
    Ok(false)
}
