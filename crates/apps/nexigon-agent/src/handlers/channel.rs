//! Serve one interactive invocation and serialize all frames sent to its caller.

use std::sync::Arc;

use anyhow::Context;
use nexigon_agent_protocol::FRAME_READ_TIMEOUT;
use nexigon_agent_protocol::FrameError;
use nexigon_agent_protocol::MAX_COMMAND_FRAME_LEN;
use nexigon_agent_protocol::MAX_COMMAND_ITEM_FRAME_LEN;
use nexigon_agent_protocol::read_command_frame;
use nexigon_agent_protocol::write_bounded_command_frame;
use nexigon_api::types::devices::DeviceCommandDeviceFrame;
use nexigon_api::types::devices::DeviceCommandHubFrame;
use nexigon_api::types::devices::DeviceCommandInvokeData;
use nexigon_api::types::devices::DeviceCommandItemData;
use tokio::io::AsyncRead;
use tokio::io::AsyncReadExt;
use tokio::io::AsyncWrite;
use tokio::io::AsyncWriteExt;
use tokio_util::sync::CancellationToken;
use tracing::debug;

use super::CommandRegistry;
use super::invoke_command;
use crate::config::Config;

/// Sends live output to the interactive caller, waiting for channel capacity.
pub(crate) struct CommandItemSink<'a, 'writer>(&'a CommandFrameWriter<'writer>);

impl<'a, 'writer> CommandItemSink<'a, 'writer> {
    pub(crate) fn for_invocation(
        frame_writer: Option<&'a CommandFrameWriter<'writer>>,
        request: &DeviceCommandInvokeData,
        supports_streaming: bool,
    ) -> Option<Self> {
        frame_writer
            .filter(|_| supports_streaming && request.stream_items == Some(true))
            .map(Self)
    }

    pub(crate) async fn send(&self, value: serde_json::Value) -> Result<(), String> {
        self.0
            .send(DeviceCommandDeviceFrame::Item(DeviceCommandItemData::new(
                value.into(),
            )))
            .await
            .map_err(|error| error.to_string())
    }
}

/// Serializes writes from stdout and stderr. An interrupted frame makes the
/// channel unusable for the final response.
pub(crate) struct CommandFrameWriter<'a>(tokio::sync::Mutex<FrameWriteState<'a>>);

struct FrameWriteState<'a> {
    writer: &'a mut (dyn AsyncWrite + Unpin + Send),
    incomplete: bool,
}

impl<'a> CommandFrameWriter<'a> {
    fn new(writer: &'a mut (dyn AsyncWrite + Unpin + Send)) -> Self {
        Self(tokio::sync::Mutex::new(FrameWriteState {
            writer,
            incomplete: false,
        }))
    }

    pub(crate) async fn send(&self, frame: DeviceCommandDeviceFrame) -> anyhow::Result<()> {
        let limit = if matches!(frame, DeviceCommandDeviceFrame::Item(_)) {
            MAX_COMMAND_ITEM_FRAME_LEN
        } else {
            MAX_COMMAND_FRAME_LEN
        };
        let mut state = self.0.lock().await;
        if state.incomplete {
            anyhow::bail!("cannot write after a partial command frame");
        }
        state.incomplete = true;
        let result = write_bounded_command_frame(&mut state.writer, &frame, limit).await;
        if matches!(
            result,
            Ok(()) | Err(FrameError::TooLarge { .. } | FrameError::Json(_))
        ) {
            state.incomplete = false;
        }
        result.map_err(Into::into)
    }
}

/// Handle a command invocation over a multiplex channel.
///
/// The registry determines which commands are available. The configuration
/// argument remains for compatibility with callers embedding the agent.
pub async fn handle_handler_channel(
    channel: nexigon_multiplex::Channel,
    _config: &Arc<Config>,
    registry: &Arc<CommandRegistry>,
) -> anyhow::Result<()> {
    handle_handler_channel_with_cancellation(channel, registry, CancellationToken::new()).await
}

/// Handle a command channel owned by a cancellable agent task group.
pub(crate) async fn handle_handler_channel_with_cancellation(
    channel: nexigon_multiplex::Channel,
    registry: &CommandRegistry,
    cancellation: CancellationToken,
) -> anyhow::Result<()> {
    let (mut chan_writer, mut chan_reader) = channel.split();

    let frame = tokio::select! {
        biased;
        () = cancellation.cancelled() => return Ok(()),
        result = read_initial_hub_frame(&mut chan_reader) => result,
    };
    let frame = match frame {
        Ok(frame) => frame,
        Err(error) => {
            chan_writer.shutdown().await.ok();
            return Err(error);
        }
    };
    let DeviceCommandHubFrame::Invoke(request) = frame;

    let invocation_cancellation = cancellation.child_token();
    let output = CommandFrameWriter::new(&mut chan_writer);
    let done = {
        let invocation =
            invoke_command(registry, &request, Some(&output), &invocation_cancellation);
        tokio::pin!(invocation);
        let mut unexpected_data = [0];
        tokio::select! {
            biased;
            result = chan_reader.read(&mut unexpected_data) => {
                debug!(?result, "command peer closed the channel or sent unexpected data");
                invocation_cancellation.cancel();
                // Allow the handler to signal the group and reap its child.
                if let Err(error) = invocation.await {
                    debug!(?error, "command ended after the peer disconnected");
                }
                return Ok(());
            }
            result = &mut invocation => result?,
        }
    };
    tokio::select! {
        () = invocation_cancellation.cancelled() => Ok(()),
        result = output.send(DeviceCommandDeviceFrame::Done(done)) => result,
    }
}

async fn read_initial_hub_frame(
    reader: &mut (impl AsyncRead + Unpin),
) -> anyhow::Result<DeviceCommandHubFrame> {
    tokio::time::timeout(FRAME_READ_TIMEOUT, read_command_frame(reader))
        .await
        .context("timed out waiting for the initial hub command frame")?
        .context("failed to read hub command frame")
}

#[cfg(test)]
mod tests {
    use super::super::invoke_registered_command;
    use super::*;
    use nexigon_api::types::properties::DeviceCommandDescriptor;
    use nexigon_api::types::properties::DeviceCommandStream;
    use serde_json::json;

    /// Built-ins receive a sink only on opted-in interactive invocations, and
    /// rejecting an oversized item leaves the channel usable for valid items.
    #[tokio::test]
    async fn builtin_items_require_interactive_opt_in_and_fit_the_frame_limit() {
        let mut registry = CommandRegistry::default();
        registry.register_builtin(
            DeviceCommandDescriptor::new("test-stream".to_owned())
                .with_stream(Some(DeviceCommandStream::new())),
            Arc::new(|_, items| {
                Box::pin(async move {
                    let Some(items) = items else {
                        return Ok(Some(json!("no stream")));
                    };
                    let too_large = json!("x".repeat(MAX_COMMAND_ITEM_FRAME_LEN));
                    assert!(items.send(too_large).await.is_err());
                    items.send(json!(null)).await?;
                    items.send(json!({"reading": 42})).await?;
                    Ok(Some(json!("streamed")))
                })
            }),
        );

        let (mut writer, mut reader) = tokio::io::duplex(MAX_COMMAND_ITEM_FRAME_LEN + 1024);
        let frames = CommandFrameWriter::new(&mut writer);
        let request = DeviceCommandInvokeData::new("test-stream".to_owned(), json!(null).into());
        let ordinary = invoke_command(
            &registry,
            &request,
            Some(&frames),
            &CancellationToken::new(),
        )
        .await
        .unwrap();
        assert_eq!(
            ordinary.output.map(serde_json::Value::from),
            Some(json!("no stream"))
        );

        let request = request.with_stream_items(Some(true));
        let fleet = invoke_registered_command(&registry, request.clone()).await;
        assert_eq!(
            fleet.output.map(serde_json::Value::from),
            Some(json!("no stream"))
        );

        let result = invoke_command(
            &registry,
            &request,
            Some(&frames),
            &CancellationToken::new(),
        )
        .await
        .unwrap();
        assert_eq!(
            result.output.map(serde_json::Value::from),
            Some(json!("streamed"))
        );
        for expected in [json!(null), json!({"reading": 42})] {
            let frame = read_command_frame::<DeviceCommandDeviceFrame>(&mut reader)
                .await
                .unwrap();
            let DeviceCommandDeviceFrame::Item(item) = frame else {
                panic!("expected an item frame");
            };
            assert_eq!(serde_json::Value::from(item.value), expected);
        }
    }

    /// Cancelling a backpressured item cannot corrupt the stream with a later frame.
    #[tokio::test]
    async fn interrupted_item_prevents_further_frames() {
        let (mut writer, mut reader) = tokio::io::duplex(8);
        let frames = CommandFrameWriter::new(&mut writer);
        let items = CommandItemSink(&frames);
        {
            let item = items.send(json!("first"));
            tokio::pin!(item);
            assert!(futures::poll!(&mut item).is_pending());
        }
        let mut data = [0; 8];
        reader.read_exact(&mut data).await.unwrap();
        assert_eq!(&data[4..], b"{\"ty");
        let next_item = items.send(json!("second"));
        tokio::pin!(next_item);
        assert!(matches!(
            futures::poll!(&mut next_item),
            std::task::Poll::Ready(Err(_))
        ));
    }
}
