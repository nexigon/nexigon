//! Authorize incoming channels, reserve capacity and serve the selected endpoint.

use std::net::Ipv4Addr;
use std::net::SocketAddr;
use std::num::NonZeroU16;
use std::sync::Arc;
use std::time::Duration;

use anyhow::Context;
use anyhow::bail;
use futures::Stream;
use futures::StreamExt;
use nexigon_multiplex::Channel;
use nexigon_multiplex::ConnectionEvent;
use tokio::net::TcpStream;
use tokio::sync::Semaphore;
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;
use tracing::debug;
use tracing::info;
use tracing::warn;

use super::ChannelServices;
use super::tasks::SupervisedTask;
use super::tasks::TaskKind;
#[cfg(all(target_os = "linux", feature = "docker"))]
use crate::docker::Docker;
use crate::handlers;
use crate::handlers::CommandRegistry;
#[cfg(target_os = "linux")]
use crate::terminal::TerminalSettings;

#[cfg(target_os = "linux")]
const MAX_CONCURRENT_TERMINALS: usize = 4;
const TCP_CONNECT_TIMEOUT: Duration = Duration::from_secs(10);

#[derive(Clone)]
pub(crate) struct EndpointLimits {
    #[cfg(target_os = "linux")]
    terminals: Arc<Semaphore>,
    commands: Arc<Semaphore>,
    tcp_connect_timeout: Duration,
}

impl EndpointLimits {
    pub(crate) fn new(commands: Arc<Semaphore>) -> Self {
        Self {
            #[cfg(target_os = "linux")]
            terminals: Arc::new(Semaphore::new(MAX_CONCURRENT_TERMINALS)),
            commands,
            tcp_connect_timeout: TCP_CONNECT_TIMEOUT,
        }
    }
}

pub(crate) async fn run_connection_event_loop<S, E>(
    connection: S,
    services: ChannelServices,
    limits: EndpointLimits,
    task_tx: mpsc::Sender<SupervisedTask>,
    cancellation: CancellationToken,
) -> anyhow::Result<()>
where
    S: Stream<Item = Result<ConnectionEvent, E>> + Send + 'static,
    E: std::fmt::Display,
{
    tokio::pin!(connection);
    loop {
        tokio::select! {
            biased;
            () = cancellation.cancelled() => return Ok(()),
            event = connection.next() => {
                let Some(event) = event else {
                    info!("connection stream ended");
                    return Ok(());
                };
                match event {
                    Ok(ConnectionEvent::RequestChannel(request)) => {
                        handle_channel_request(
                            request,
                            &services,
                            &limits,
                            &task_tx,
                            &cancellation,
                        );
                    }
                    Ok(ConnectionEvent::Connected) => {}
                    Ok(ConnectionEvent::Closed) => {
                        info!("connection closed");
                        return Ok(());
                    }
                    Err(error) => bail!("connection error: {error}"),
                }
            }
        }
    }
}

fn handle_channel_request(
    request: nexigon_multiplex::ChannelRequest,
    services: &ChannelServices,
    limits: &EndpointLimits,
    task_tx: &mpsc::Sender<SupervisedTask>,
    cancellation: &CancellationToken,
) {
    let endpoint = match std::str::from_utf8(request.endpoint()) {
        Ok(endpoint) => endpoint,
        Err(_) => {
            request.reject(b"invalid endpoint");
            return;
        }
    };
    debug!(endpoint, "channel request");

    if let Some(port) = endpoint.strip_prefix("forward/tcp/") {
        let Ok(port) = port.parse::<NonZeroU16>() else {
            request.reject(b"invalid TCP forwarding endpoint");
            return;
        };
        start_forwarding(
            request,
            port,
            services,
            limits.tcp_connect_timeout,
            task_tx,
            cancellation,
        );
        return;
    }

    let service = match Service::resolve(endpoint, services) {
        Ok(service) => service,
        Err(reason) => {
            request.reject(reason.as_bytes());
            return;
        }
    };
    #[cfg(target_os = "linux")]
    let terminal_admission = (
        TaskKind::Terminal,
        &limits.terminals,
        "too many concurrent terminal sessions",
    );
    let (kind, slots, busy) = match &service {
        Service::Command(_) => (
            TaskKind::Handler,
            &limits.commands,
            "too many concurrent commands",
        ),
        #[cfg(target_os = "linux")]
        Service::Terminal { .. } => terminal_admission,
        #[cfg(all(target_os = "linux", feature = "docker"))]
        Service::Console { .. } => terminal_admission,
    };
    // Reserve both resources before telling the peer that its channel is open.
    let Ok(permit) = slots.clone().try_acquire_owned() else {
        request.reject(busy.as_bytes());
        return;
    };
    let Ok(task_slot) = task_tx.clone().try_reserve_owned() else {
        request.reject(b"agent task queue is full");
        return;
    };
    let cancellation = cancellation.clone();
    request.accept(move |channel| {
        task_slot.send(SupervisedTask::new(kind, async move {
            let _permit = permit;
            service.serve(channel, cancellation).await
        }));
    });
}

/// An authorized endpoint with the resources its handler needs.
enum Service {
    Command(Arc<CommandRegistry>),
    #[cfg(target_os = "linux")]
    Terminal {
        settings: Arc<TerminalSettings>,
        user: Option<String>,
    },
    #[cfg(all(target_os = "linux", feature = "docker"))]
    Console {
        docker: Arc<Docker>,
        request: crate::docker::exec::ExecRequest,
    },
}

impl Service {
    fn resolve(endpoint: &str, services: &ChannelServices) -> Result<Self, String> {
        if endpoint == "handler" {
            return services
                .command_registry
                .clone()
                .map(Self::Command)
                .ok_or_else(|| "commands not enabled".to_owned());
        }
        if endpoint == "terminal" || endpoint.starts_with("terminal/") {
            #[cfg(target_os = "linux")]
            {
                let settings = services
                    .terminal
                    .clone()
                    .ok_or("terminal not enabled or terminal user invalid")?;
                return Ok(Self::Terminal {
                    settings,
                    user: endpoint.strip_prefix("terminal/").map(str::to_owned),
                });
            }
            #[cfg(not(target_os = "linux"))]
            return Err("terminal not supported on this platform".into());
        }
        #[cfg(feature = "docker")]
        if let Some(target) = endpoint.strip_prefix(crate::docker::exec::ENDPOINT_PREFIX) {
            #[cfg(target_os = "linux")]
            {
                let docker = services
                    .docker
                    .as_ref()
                    .filter(|docker| docker.settings().exec_allowed())
                    .ok_or("container consoles not enabled")?;
                let request = crate::docker::exec::ExecRequest::parse(target)?;
                return Ok(Self::Console {
                    docker: docker.clone(),
                    request,
                });
            }
            #[cfg(not(target_os = "linux"))]
            {
                let _ = (target, &services.docker);
                return Err("container consoles not supported on this platform".into());
            }
        }
        warn!(endpoint, "unknown endpoint requested");
        Err("unknown endpoint".into())
    }

    async fn serve(self, channel: Channel, cancellation: CancellationToken) -> anyhow::Result<()> {
        match self {
            Self::Command(registry) => {
                handlers::handle_handler_channel_with_cancellation(channel, &registry, cancellation)
                    .await
            }
            #[cfg(target_os = "linux")]
            Self::Terminal { settings, user } => {
                crate::terminal::handle_terminal_session_with_cancellation(
                    channel,
                    &settings,
                    user.as_deref(),
                    cancellation,
                )
                .await
            }
            #[cfg(all(target_os = "linux", feature = "docker"))]
            Self::Console { docker, request } => {
                crate::docker::exec::handle_exec_session(channel, docker, request, cancellation)
                    .await
            }
        }
    }
}

/// TCP requests stay unaccepted until the local service is reachable.
fn start_forwarding(
    request: nexigon_multiplex::ChannelRequest,
    port: NonZeroU16,
    services: &ChannelServices,
    tcp_connect_timeout: Duration,
    task_tx: &mpsc::Sender<SupervisedTask>,
    cancellation: &CancellationToken,
) {
    let port = port.get();
    let allowlisted = crate::config::tcp_forwarding_allowed(&services.config, port);
    // Only ports outside the configured allowlist need confirmation from Rugix Ctrl.
    #[cfg(feature = "rugix-apps")]
    let app_exports = services
        .app_exports
        .as_ref()
        .filter(|_| !allowlisted)
        .cloned();
    #[cfg(feature = "rugix-apps")]
    let can_queue = allowlisted || app_exports.is_some();
    #[cfg(not(feature = "rugix-apps"))]
    let can_queue = allowlisted;
    if !can_queue {
        request.reject(b"TCP forwarding port is not allowed");
        return;
    }
    let Ok(task_slot) = task_tx.clone().try_reserve_owned() else {
        request.reject(b"agent task queue is full");
        return;
    };
    let task_tx = task_tx.clone();
    let cancellation = cancellation.clone();
    task_slot.send(SupervisedTask::new(TaskKind::TcpConnect, async move {
        #[cfg(feature = "rugix-apps")]
        if let Some(app_exports) = app_exports
            && !app_exports.permits(port).await
        {
            request.reject(b"TCP forwarding port is not allowed");
            return Ok(());
        }
        connect_tcp_forwarding(request, port, tcp_connect_timeout, task_tx, cancellation).await
    }));
}

async fn connect_tcp_forwarding(
    request: nexigon_multiplex::ChannelRequest,
    port: u16,
    connect_timeout: Duration,
    task_tx: mpsc::Sender<SupervisedTask>,
    cancellation: CancellationToken,
) -> anyhow::Result<()> {
    let address = SocketAddr::new(Ipv4Addr::LOCALHOST.into(), port);
    let connect = tokio::time::timeout(connect_timeout, TcpStream::connect(address));
    let mut tcp = tokio::select! {
        () = cancellation.cancelled() => return Ok(()),
        result = connect => match result {
            Ok(Ok(tcp)) => tcp,
            Ok(Err(error)) => {
                debug!(?error, %address, "local TCP forwarding target is unavailable");
                request.reject(b"local TCP forwarding target is unavailable");
                return Ok(());
            }
            Err(_) => {
                debug!(%address, "local TCP forwarding connection timed out");
                request.reject(b"local TCP forwarding target timed out");
                return Ok(());
            }
        }
    };

    let Ok(task_slot) = task_tx.try_reserve_owned() else {
        request.reject(b"agent task queue is full");
        return Ok(());
    };
    request.accept(move |mut channel| {
        task_slot.send(SupervisedTask::new(TaskKind::TcpForward, async move {
            tokio::select! {
                () = cancellation.cancelled() => Ok(()),
                result = tokio::io::copy_bidirectional(&mut channel, &mut tcp) => {
                    result
                        .map(|_| ())
                        .context("TCP forwarding relay failed")
                }
            }
        }));
    });
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::super::command_slots;
    use super::super::tasks::SessionTasks;
    use super::ChannelServices;
    use super::EndpointLimits;
    #[cfg(target_os = "linux")]
    use super::MAX_CONCURRENT_TERMINALS;
    use super::TCP_CONNECT_TIMEOUT;
    use super::run_connection_event_loop;
    use crate::config::Config;
    use crate::handlers::CommandRegistry;
    use bytes::Bytes;
    use futures::StreamExt;
    use futures::future::join_all;
    use nexigon_multiplex::Connection;
    use nexigon_multiplex::ConnectionEvent;
    use nexigon_multiplex::ConnectionRef;
    use nexigon_multiplex::OpenError;
    use nexigon_multiplex::transport::InMemory;
    use std::net::Ipv4Addr;
    use std::path::PathBuf;
    use std::sync::Arc;
    use std::time::Duration;

    use tokio::io::AsyncReadExt;
    use tokio::io::AsyncWriteExt;
    use tokio::sync::mpsc;
    use tokio::task::JoinHandle;
    use tokio_util::sync::CancellationToken;

    struct EndpointTestAgent {
        hub_ref: ConnectionRef,
        #[cfg(target_os = "linux")]
        terminals: Arc<tokio::sync::Semaphore>,
        cancellation: CancellationToken,
        agent: JoinHandle<anyhow::Result<()>>,
        hub: JoinHandle<()>,
    }

    impl EndpointTestAgent {
        async fn start() -> Self {
            Self::with_config(Config::new(PathBuf::from("unused-fingerprint"))).await
        }

        /// Start an agent with one explicitly allowed TCP destination.
        async fn forwarding(port: u16) -> Self {
            Self::forwarding_with_connect_timeout(port, TCP_CONNECT_TIMEOUT).await
        }

        /// Start an agent with one TCP destination and a test-controlled connect timeout.
        async fn forwarding_with_connect_timeout(port: u16, connect_timeout: Duration) -> Self {
            let config = toml::from_str(&format!(
                "fingerprint-script = 'unused'\n[forwarding]\nenabled = true\nallowed-tcp-ports = [{port}]"
            ))
            .unwrap();
            Self::with_config_and_connect_timeout(config, connect_timeout).await
        }

        /// Run real channel handling and task supervision with the supplied policy.
        async fn with_config(config: Config) -> Self {
            Self::with_config_and_connect_timeout(config, TCP_CONNECT_TIMEOUT).await
        }

        async fn with_config_and_connect_timeout(
            config: Config,
            connect_timeout: Duration,
        ) -> Self {
            let (hub_transport, agent_transport) = InMemory::<Bytes, Bytes>::new_buffered(64);
            let multiplex_settings = crate::config::multiplex_settings(&config).unwrap();
            let hub_limits = crate::connection::hub_connection_limits(multiplex_settings);
            let mut hub_connection = Connection::with_limits(hub_transport, hub_limits);
            let agent_connection = Connection::with_limits(
                agent_transport,
                crate::connection::hub_connection_limits(multiplex_settings),
            );
            let hub_ref = hub_connection.make_ref();
            let hub = tokio::spawn(async move {
                while let Some(event) = hub_connection.next().await {
                    match event {
                        Ok(ConnectionEvent::Connected) => {}
                        Ok(ConnectionEvent::RequestChannel(request)) => {
                            request.reject(b"not supported by test hub");
                        }
                        Ok(ConnectionEvent::Closed) | Err(_) => break,
                    }
                }
            });

            let cancellation = CancellationToken::new();
            let agent_cancellation = cancellation.clone();
            let mut limits = EndpointLimits::new(command_slots());
            limits.tcp_connect_timeout = connect_timeout;
            #[cfg(target_os = "linux")]
            let terminals = limits.terminals.clone();
            let agent = tokio::spawn(async move {
                let command_registry = config
                    .commands
                    .as_ref()
                    .filter(|commands| commands.enabled == Some(true))
                    .map(|_| Arc::new(CommandRegistry::default()));
                let config = Arc::new(config);
                let supervisor_queue_capacity = crate::config::multiplex_settings(&config)
                    .unwrap()
                    .supervisor_queue_capacity();
                let services = ChannelServices {
                    #[cfg(target_os = "linux")]
                    terminal: crate::terminal::TerminalSettings::from_config(&config).map(Arc::new),
                    config,
                    command_registry,
                    #[cfg(feature = "docker")]
                    docker: None,
                    #[cfg(feature = "rugix-apps")]
                    app_exports: None,
                };
                let mut tasks = SessionTasks::spawn(
                    supervisor_queue_capacity,
                    agent_cancellation,
                    |sender, stopping| {
                        run_connection_event_loop(
                            agent_connection,
                            services,
                            limits,
                            sender,
                            stopping,
                        )
                    },
                );
                let result = tasks.supervise().await;
                tasks.close().await;
                result
            });

            Self {
                hub_ref,
                #[cfg(target_os = "linux")]
                terminals,
                cancellation,
                agent,
                hub,
            }
        }

        async fn stop(self) {
            self.cancellation.cancel();
            tokio::time::timeout(Duration::from_secs(2), self.agent)
                .await
                .expect("agent supervisor did not stop")
                .expect("agent supervisor panicked")
                .expect("agent supervisor failed");
            self.hub.abort();
            let _ = self.hub.await;
        }
    }

    /// Saturate the handler slots with clients that open a channel but never send a
    /// frame.
    #[tokio::test(start_paused = true)]
    async fn idle_commands_release_capacity_after_the_frame_deadline() {
        let config =
            toml::from_str("fingerprint-script = 'unused'\n[commands]\nenabled = true").unwrap();
        let mut agent = EndpointTestAgent::with_config(config).await;
        let mut channels = Vec::new();
        for _ in 0..nexigon_agent_protocol::MAX_CONCURRENT_COMMANDS {
            channels.push(agent.hub_ref.open(b"handler").await.unwrap());
        }
        let tick = Duration::from_secs(1);
        tokio::time::advance(nexigon_agent_protocol::FRAME_READ_TIMEOUT - tick).await;
        let result = agent.hub_ref.open(b"handler").await;
        assert!(matches!(result, Err(OpenError::Rejected(ref rejection))
            if rejection.reason() == b"too many concurrent commands"));

        tokio::time::advance(tick).await;
        tokio::time::timeout(Duration::from_millis(10), async {
            for mut channel in channels {
                assert_eq!(channel.read(&mut [0]).await.unwrap(), 0);
            }
        })
        .await
        .expect("idle channels remained open past the frame deadline");
        agent
            .hub_ref
            .open(b"handler")
            .await
            .expect("freed command slot");
        agent.stop().await;
    }

    /// Check terminal admission without starting a shell.
    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn terminal_admission_recovers_after_a_slot_is_released() {
        let config = toml::from_str(
            "fingerprint-script = 'unused'\n[terminal]\nenabled = true\nallowed-users = []",
        )
        .unwrap();
        let mut agent = EndpointTestAgent::with_config(config).await;
        let busy = agent
            .terminals
            .clone()
            .try_acquire_many_owned(MAX_CONCURRENT_TERMINALS as u32)
            .unwrap();
        let result = agent.hub_ref.open(b"terminal").await;
        assert!(matches!(result, Err(OpenError::Rejected(ref rejection))
            if rejection.reason() == b"too many concurrent terminal sessions"));
        drop(busy);
        agent
            .hub_ref
            .open(b"terminal")
            .await
            .expect("freed terminal slot");
        agent.stop().await;
    }

    /// A browser-sized burst can establish far more than the legacy 24 connections.
    #[tokio::test]
    async fn live_forwarding_accepts_large_browser_burst() {
        const CONCURRENT_FORWARDINGS: usize = 128;

        let listener = tokio::net::TcpListener::bind((Ipv4Addr::LOCALHOST, 0))
            .await
            .expect("bind forwarding target");
        let port = listener.local_addr().unwrap().port();
        let (accepted_tx, mut accepted_rx) = mpsc::channel(CONCURRENT_FORWARDINGS);
        let accept_driver = tokio::spawn(async move {
            while let Ok((stream, _)) = listener.accept().await {
                if accepted_tx.send(stream).await.is_err() {
                    break;
                }
            }
        });
        let agent = EndpointTestAgent::forwarding(port).await;
        let endpoint = format!("forward/tcp/{port}");
        let mut channels = Vec::new();
        let mut local_streams = Vec::new();

        let channel_requests = (0..CONCURRENT_FORWARDINGS).map(|_| {
            let mut hub_ref = agent.hub_ref.clone();
            let endpoint = endpoint.clone();
            async move {
                tokio::time::timeout(Duration::from_secs(2), hub_ref.open(endpoint.as_bytes()))
                    .await
                    .expect("forwarding request timed out")
                    .expect("forwarding request was rejected")
            }
        });
        channels.extend(join_all(channel_requests).await);
        for _ in 0..CONCURRENT_FORWARDINGS {
            local_streams.push(
                tokio::time::timeout(Duration::from_secs(2), accepted_rx.recv())
                    .await
                    .expect("forwarding target was not connected")
                    .expect("forwarding accept driver stopped"),
            );
        }

        drop(channels);
        drop(local_streams);
        agent.stop().await;
        accept_driver.abort();
        let _ = accept_driver.await;
    }

    #[tokio::test]
    async fn malformed_endpoints_are_rejected_without_stopping_the_connection() {
        let mut agent = EndpointTestAgent::start().await;

        let invalid_utf8 =
            tokio::time::timeout(Duration::from_secs(2), agent.hub_ref.open(&[0xff, 0xfe]))
                .await
                .expect("invalid UTF-8 request timed out");
        assert!(invalid_utf8.is_err());

        let invalid_port = tokio::time::timeout(
            Duration::from_secs(2),
            agent.hub_ref.open(b"forward/tcp/not-a-port"),
        )
        .await
        .expect("invalid port request timed out");
        assert!(invalid_port.is_err());

        let follow_up = tokio::time::timeout(
            Duration::from_secs(2),
            agent.hub_ref.open(b"still-connected"),
        )
        .await
        .expect("follow-up request timed out");
        assert!(follow_up.is_err());
        assert!(!agent.agent.is_finished());

        agent.stop().await;
    }

    /// Missing, disabled, or non-matching forwarding policies never reach the target.
    #[tokio::test]
    async fn forwarding_policy_rejects_before_connecting() {
        let listener = tokio::net::TcpListener::bind((Ipv4Addr::LOCALHOST, 0))
            .await
            .unwrap();
        let port = listener.local_addr().unwrap().port();
        let policies = [
            String::new(),
            "[forwarding]".to_owned(),
            format!("[forwarding]\nallowed-tcp-ports = [{port}]"),
            "[forwarding]\nallow-all-ports = true".to_owned(),
            format!("[forwarding]\nenabled = false\nallowed-tcp-ports = [{port}]"),
            "[forwarding]\nenabled = false\nallow-all-ports = true".to_owned(),
            "[forwarding]\nenabled = true".to_owned(),
            "[forwarding]\nenabled = true\nallowed-tcp-ports = []".to_owned(),
            format!(
                "[forwarding]\nenabled = true\nallowed-tcp-ports = [{}]",
                if port == 1 { 2 } else { 1 }
            ),
        ];
        for policy in policies {
            let config =
                toml::from_str(&format!("fingerprint-script = 'unused'\n{policy}")).unwrap();
            let mut agent = EndpointTestAgent::with_config(config).await;
            let endpoint = format!("forward/tcp/{port}");
            let result = tokio::time::timeout(
                Duration::from_secs(2),
                agent.hub_ref.open(endpoint.as_bytes()),
            )
            .await
            .expect("denied forwarding request timed out");
            assert!(
                matches!(result, Err(OpenError::Rejected(ref rejection)) if rejection.reason() == b"TCP forwarding port is not allowed"),
                "policy: {policy}"
            );
            assert!(
                tokio::time::timeout(Duration::from_millis(50), listener.accept())
                    .await
                    .is_err(),
                "denied request reached the target: {policy}"
            );
            assert!(!agent.agent.is_finished());
            agent.stop().await;
        }
    }

    /// Exports authorize raw TCP independently; enabled policies can grant listed or all
    /// ports.
    #[tokio::test]
    async fn http_exports_allow_forwarding_independently_of_additional_ports() {
        let exported = tokio::net::TcpListener::bind((Ipv4Addr::LOCALHOST, 0))
            .await
            .unwrap();
        let exported_port = exported.local_addr().unwrap().port();
        let additional = tokio::net::TcpListener::bind((Ipv4Addr::LOCALHOST, 0))
            .await
            .unwrap();
        let additional_port = additional.local_addr().unwrap().port();
        let unlisted = tokio::net::TcpListener::bind((Ipv4Addr::LOCALHOST, 0))
            .await
            .unwrap();
        let unlisted_port = unlisted.local_addr().unwrap().port();
        let policies = [
            (String::new(), false, false),
            (
                format!("[forwarding]\nallowed-tcp-ports = [{additional_port}]"),
                false,
                false,
            ),
            (
                format!("[forwarding]\nenabled = false\nallowed-tcp-ports = [{additional_port}]"),
                false,
                false,
            ),
            (
                "[forwarding]\nenabled = true\nallowed-tcp-ports = []".to_owned(),
                false,
                false,
            ),
            (
                format!("[forwarding]\nenabled = true\nallowed-tcp-ports = [{additional_port}]"),
                true,
                false,
            ),
            (
                "[forwarding]\nenabled = true\nallow-all-ports = true".to_owned(),
                true,
                true,
            ),
        ];
        for (policy, additional_allowed, unlisted_allowed) in policies {
            let config = toml::from_str(&format!(
                "fingerprint-script = 'unused'\n{policy}\n[[exports]]\nprotocol = 'http'\nname = 'Web UI'\nport = {exported_port}\npath = '/ui'"
            )).unwrap();
            let mut agent = EndpointTestAgent::with_config(config).await;
            let endpoint = format!("forward/tcp/{exported_port}");
            let mut channel = tokio::time::timeout(
                Duration::from_secs(2),
                agent.hub_ref.open(endpoint.as_bytes()),
            )
            .await
            .expect("export request timed out")
            .expect("export was rejected");
            let (mut target, _) = tokio::time::timeout(Duration::from_secs(2), exported.accept())
                .await
                .expect("export target connection timed out")
                .unwrap();
            channel.write_all(b"raw TCP").await.unwrap();
            channel.flush().await.unwrap();
            let mut data = [0; 7];
            tokio::time::timeout(Duration::from_secs(2), target.read_exact(&mut data))
                .await
                .unwrap()
                .unwrap();
            assert_eq!(&data, b"raw TCP");

            for (port, listener, allowed) in [
                (additional_port, &additional, additional_allowed),
                (unlisted_port, &unlisted, unlisted_allowed),
            ] {
                let endpoint = format!("forward/tcp/{port}");
                let result = tokio::time::timeout(
                    Duration::from_secs(2),
                    agent.hub_ref.open(endpoint.as_bytes()),
                )
                .await
                .expect("forwarding request timed out");
                if allowed {
                    let _channel = result.expect("additional allowed port was rejected");
                    let _target = tokio::time::timeout(Duration::from_secs(2), listener.accept())
                        .await
                        .expect("additional target connection timed out")
                        .unwrap();
                } else {
                    assert!(
                        matches!(result, Err(OpenError::Rejected(ref rejection)) if rejection.reason() == b"TCP forwarding port is not allowed")
                    );
                    assert!(
                        tokio::time::timeout(Duration::from_millis(50), listener.accept())
                            .await
                            .is_err()
                    );
                }
            }
            agent.stop().await;
        }
    }

    /// A bound but non-listening socket is refused immediately on some operating systems
    /// and remains pending on others. Both outcomes must reject without a port race.
    #[tokio::test]
    async fn unavailable_forwarding_port_is_rejected_without_panicking() {
        let target = tokio::net::TcpSocket::new_v4().unwrap();
        target.bind((Ipv4Addr::LOCALHOST, 0).into()).unwrap();
        let port = target.local_addr().unwrap().port();
        let mut agent =
            EndpointTestAgent::forwarding_with_connect_timeout(port, Duration::from_millis(100))
                .await;
        let endpoint = format!("forward/tcp/{port}");
        let unavailable = tokio::time::timeout(
            Duration::from_secs(2),
            agent.hub_ref.open(endpoint.as_bytes()),
        )
        .await
        .expect("unavailable forwarding request timed out");
        assert!(matches!(
            unavailable,
            Err(OpenError::Rejected(ref rejection))
                if matches!(
                    rejection.reason(),
                    b"local TCP forwarding target is unavailable"
                        | b"local TCP forwarding target timed out"
                )
        ));
        assert!(!agent.agent.is_finished());
        agent.stop().await;
    }

    /// Port zero and malformed or out-of-range endpoints cannot bypass an enabled policy.
    #[tokio::test]
    async fn invalid_forwarding_ports_are_rejected() {
        let mut agent = EndpointTestAgent::forwarding(80).await;
        for port in ["0", "65536", "-1", "*", "80/other", "127.0.0.1:80"] {
            let endpoint = format!("forward/tcp/{port}");
            let result = tokio::time::timeout(
                Duration::from_secs(2),
                agent.hub_ref.open(endpoint.as_bytes()),
            )
            .await
            .expect("invalid request timed out");
            assert!(
                matches!(result, Err(OpenError::Rejected(ref rejection)) if rejection.reason() == b"invalid TCP forwarding endpoint")
            );
        }
        agent.stop().await;
    }

    /// Stopping the agent closes an allowed relay after it has transferred data.
    #[tokio::test]
    async fn shutdown_closes_an_active_forwarding_relay() {
        let listener = tokio::net::TcpListener::bind((Ipv4Addr::LOCALHOST, 0))
            .await
            .expect("bind local forwarding target");
        let port = listener.local_addr().unwrap().port();
        let accept = tokio::spawn(async move { listener.accept().await.unwrap().0 });
        let mut agent = EndpointTestAgent::forwarding(port).await;
        let endpoint = format!("forward/tcp/{port}");
        let mut channel = tokio::time::timeout(
            Duration::from_secs(2),
            agent.hub_ref.open(endpoint.as_bytes()),
        )
        .await
        .expect("forwarding request timed out")
        .expect("forwarding request rejected");
        let mut local = tokio::time::timeout(Duration::from_secs(2), accept)
            .await
            .expect("forwarding target was not connected")
            .expect("forwarding target accept task panicked");

        channel.write_all(b"probe").await.unwrap();
        channel.flush().await.unwrap();
        let mut probe = [0u8; 5];
        tokio::time::timeout(Duration::from_secs(2), local.read_exact(&mut probe))
            .await
            .expect("forwarded data was not delivered")
            .expect("reading forwarded data failed");
        assert_eq!(&probe, b"probe");

        agent.stop().await;
        let mut byte = [0u8; 1];
        let closed = tokio::time::timeout(Duration::from_secs(1), local.read(&mut byte))
            .await
            .expect("forwarding socket was left open");
        assert!(
            matches!(closed, Ok(0))
                || matches!(closed, Err(ref error) if error.kind() == std::io::ErrorKind::ConnectionReset),
            "forwarding socket remained usable: {closed:?}"
        );
    }
}
