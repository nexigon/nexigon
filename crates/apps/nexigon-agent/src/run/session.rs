//! Identify the device while the connection driver is already serving channels.

use anyhow::Context;
use nexigon_client::WebsocketConnection;
use nexigon_ids::ids::DeviceId;
use nexigon_multiplex::ConnectionRef;
use tokio_util::sync::CancellationToken;
use tracing::info;
use tracing::warn;

use super::SessionSettings;
use super::channels::EndpointLimits;
use super::channels::run_connection_event_loop;
use super::tasks::SessionTasks;
use super::tasks::run_until_cancelled;
use crate::device_api::identify_device;
use crate::hub_link::LinkController;
use crate::reconnect::Reconnector;

/// Tasks serving the channels of one connection.
pub(crate) struct Session {
    pub(crate) device_id: DeviceId,
    pub(crate) connection_ref: ConnectionRef,
    tasks: SessionTasks,
}

impl Session {
    /// Start serving `connection` and identify the device.
    ///
    /// Returns `None` if `shutdown` is cancelled before the device is
    /// identified.
    #[tracing::instrument(level = "debug", skip_all)]
    async fn start(
        connection: WebsocketConnection,
        settings: &SessionSettings,
        shutdown: &CancellationToken,
    ) -> anyhow::Result<Option<Self>> {
        let mut connection_ref = connection.make_ref();
        let tasks = SessionTasks::spawn(
            settings.supervisor_queue_capacity,
            shutdown.child_token(),
            |sender, stopping| {
                run_connection_event_loop(
                    connection,
                    settings.services.clone(),
                    EndpointLimits::new(settings.command_slots.clone()),
                    sender,
                    stopping,
                )
            },
        );
        let identify = async {
            tokio::time::timeout(
                settings.identify_timeout,
                identify_device(&mut connection_ref),
            )
            .await
            .context("identifying the device timed out")?
        };
        let identified = run_until_cancelled(shutdown, identify).await;
        let device_id = match identified {
            Some(Ok(identified)) => identified,
            Some(Err(error)) => {
                tasks.close().await;
                return Err(error);
            }
            None => {
                tasks.close().await;
                return Ok(None);
            }
        };
        info!(%device_id);
        Ok(Some(Self {
            device_id,
            connection_ref,
            tasks,
        }))
    }

    /// Serve the connection until it ends or the agent shuts down.
    pub(crate) async fn run(&mut self) -> anyhow::Result<()> {
        self.tasks.supervise().await
    }

    pub(crate) async fn close(self) {
        self.tasks.close().await;
    }
}

/// Connections on which the agent runs its sessions.
// The agent holds a single value, so its size does not matter.
#[allow(clippy::large_enum_variant)]
pub(crate) enum Connections {
    /// One established connection, after which the agent stops.
    Single(Option<WebsocketConnection>),
    /// Connections established, and re-established after losing them, by a
    /// [`Reconnector`].
    Reconnecting(Reconnector),
}

impl Connections {
    /// Record that a session has started on the last connection.
    fn session_started(&mut self) {
        if let Self::Reconnecting(reconnector) = self {
            reconnector.session_started();
        }
    }

    /// Next connection, or `None` if the agent stops.
    async fn next(
        &mut self,
        link: &LinkController,
        shutdown: &CancellationToken,
    ) -> anyhow::Result<Option<WebsocketConnection>> {
        match self {
            Self::Single(connection) => Ok(connection.take()),
            Self::Reconnecting(reconnector) => reconnector.connect(link, shutdown).await,
        }
    }

    /// Retry failed identifications only when a new connection can be established.
    pub(crate) async fn next_session(
        &mut self,
        settings: &SessionSettings,
        controller: &LinkController,
        shutdown: &CancellationToken,
    ) -> anyhow::Result<Option<Session>> {
        loop {
            // Both futures are large enough to overflow debug-build stacks.
            let Some(connection) = Box::pin(self.next(controller, shutdown)).await? else {
                return Ok(None);
            };
            match Box::pin(Session::start(connection, settings, shutdown)).await {
                Ok(Some(session)) => {
                    self.session_started();
                    return Ok(Some(session));
                }
                Ok(None) => return Ok(None),
                Err(error) => {
                    warn!(
                        error = format!("{error:#}"),
                        "failed to start a session with Nexigon Hub"
                    );
                    controller.attempt_failed(format!("{error:#}"));
                    if matches!(self, Self::Single(_)) {
                        return Err(error);
                    }
                }
            }
        }
    }
}
