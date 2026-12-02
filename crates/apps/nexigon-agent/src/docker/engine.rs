//! Client of the Docker Engine API, which Docker and Podman serve on a Unix
//! socket.
//!
//! [`Engine`] performs the operations of the integration that the API covers and
//! returns the types of [`super::api`]. Errors carry the message of the engine,
//! which the commands report to Nexigon Hub.

use std::collections::HashMap;
use std::path::Path;
use std::time::Duration;

use anyhow::Context;
use anyhow::anyhow;
use bytes::Bytes;
use futures::Stream;
use futures::StreamExt;
use reqwest::Method;
use reqwest::RequestBuilder;
use reqwest::Response;
use reqwest::StatusCode;
use reqwest::Url;
use serde::Serialize;
use serde::de::DeserializeOwned;

use super::api;

/// Base URL of requests, whose host the Unix socket replaces.
const BASE_URL: &str = "http://engine/";
/// Time after which a request fails, except for consoles.
const REQUEST_TIMEOUT: Duration = Duration::from_secs(120);
/// Size limit of a single stats sample, which bounds the memory of the agent.
const MAX_STATS_SAMPLE_BYTES: usize = 1024 * 1024;

/// Client of the Docker Engine API.
#[derive(Debug, Clone)]
pub(crate) struct Engine {
    client: reqwest::Client,
}

impl Engine {
    /// Create a client that connects to the engine's API socket.
    #[cfg(unix)]
    pub(crate) fn new(socket: &Path) -> anyhow::Result<Self> {
        let client = reqwest::Client::builder()
            .unix_socket(socket)
            .build()
            .context("failed to create the client of the container engine")?;
        Ok(Self { client })
    }

    #[cfg(not(unix))]
    pub(crate) fn new(_socket: &Path) -> anyhow::Result<Self> {
        anyhow::bail!("the Docker integration requires Unix sockets")
    }

    pub(crate) async fn version(&self) -> anyhow::Result<api::Version> {
        self.get(&["version"], &[]).await
    }

    pub(crate) async fn info(&self) -> anyhow::Result<api::Info> {
        self.get(&["info"], &[]).await
    }

    /// List all containers, including stopped ones.
    pub(crate) async fn containers(&self) -> anyhow::Result<Vec<api::Container>> {
        self.get(&["containers", "json"], &[("all", "true".to_owned())])
            .await
    }

    pub(crate) async fn inspect_container(
        &self,
        container: &str,
    ) -> anyhow::Result<api::ContainerInspect> {
        self.get(&["containers", container, "json"], &[]).await
    }

    pub(crate) async fn start_container(&self, container: &str) -> anyhow::Result<()> {
        self.send_empty(Method::POST, &["containers", container, "start"], &[])
            .await
    }

    pub(crate) async fn stop_container(&self, container: &str) -> anyhow::Result<()> {
        self.send_empty(Method::POST, &["containers", container, "stop"], &[])
            .await
    }

    pub(crate) async fn restart_container(&self, container: &str) -> anyhow::Result<()> {
        self.send_empty(Method::POST, &["containers", container, "restart"], &[])
            .await
    }

    pub(crate) async fn remove_container(
        &self,
        container: &str,
        force: bool,
        volumes: bool,
    ) -> anyhow::Result<()> {
        self.send_empty(
            Method::DELETE,
            &["containers", container],
            &[("force", force.to_string()), ("v", volumes.to_string())],
        )
        .await
    }

    /// Read the most recent `tail` lines of the log output of a container with
    /// timestamps, and with `follow`, new output until the container stops.
    ///
    /// `since` is a Unix time with nanoseconds, such as `1700000000.000000001`.
    /// The output arrives in chunks, so that callers can bound their memory.
    pub(crate) async fn logs(
        &self,
        container: &str,
        tail: u32,
        since: Option<String>,
        follow: bool,
    ) -> anyhow::Result<impl Stream<Item = reqwest::Result<Bytes>> + use<>> {
        let query = logs_query(tail, since, follow);
        let request = self.request(Method::GET, &["containers", container, "logs"], &query);
        // Followed output has no end, so only the response must arrive in time.
        let response = tokio::time::timeout(REQUEST_TIMEOUT, request.send())
            .await
            .context("the container engine did not respond in time")?
            .context("failed to reach the container engine")?;
        if !response.status().is_success() {
            return Err(engine_error(response).await);
        }
        Ok(response.bytes_stream())
    }

    /// Sample the resource usage of a running container.
    ///
    /// The engine reports the CPU usage of a sample relative to the previous one,
    /// which Podman omits from the first sample of a stream. The second sample of
    /// the stream therefore has meaningful values on both engines.
    pub(crate) async fn stats(&self, container: &str) -> anyhow::Result<api::Stats> {
        let samples = self.follow_stats(container).await?;
        let mut samples = std::pin::pin!(samples);
        let stopped = "the container stopped before its statistics were sampled";
        samples.next().await.context(stopped)??;
        samples.next().await.context(stopped)?
    }

    /// Sample the resource usage of a running container about every second,
    /// until it stops.
    pub(crate) async fn follow_stats(
        &self,
        container: &str,
    ) -> anyhow::Result<impl Stream<Item = anyhow::Result<api::Stats>> + use<>> {
        let request = self.request(
            Method::GET,
            &["containers", container, "stats"],
            &[("stream", "true".to_owned())],
        );
        // The samples have no end, so only the response must arrive in time.
        let response = tokio::time::timeout(REQUEST_TIMEOUT, request.send())
            .await
            .context("the container engine did not respond in time")?
            .context("failed to reach the container engine")?;
        if !response.status().is_success() {
            return Err(engine_error(response).await);
        }
        let body = Box::pin(response.bytes_stream());
        Ok(futures::stream::unfold(
            Some((body, Vec::new())),
            |state| async move {
                let (mut body, mut buffer) = state?;
                loop {
                    if let Some(end) = buffer.iter().position(|byte| *byte == b'\n') {
                        let line = buffer.drain(..=end).collect::<Vec<_>>();
                        if line.iter().all(u8::is_ascii_whitespace) {
                            continue;
                        }
                        let sample = serde_json::from_slice(&line)
                            .context("the container engine returned invalid statistics");
                        return Some((sample, Some((body, buffer))));
                    }
                    if buffer.len() > MAX_STATS_SAMPLE_BYTES {
                        let error = anyhow!("the container engine returned oversized statistics");
                        return Some((Err(error), None));
                    }
                    match body.next().await? {
                        Ok(chunk) => buffer.extend_from_slice(&chunk),
                        Err(error) => {
                            let error = anyhow::Error::new(error)
                                .context("failed to read the container statistics");
                            return Some((Err(error), None));
                        }
                    }
                }
            },
        ))
    }

    pub(crate) async fn images(&self) -> anyhow::Result<Vec<api::Image>> {
        self.get(&["images", "json"], &[("all", "false".to_owned())])
            .await
    }

    pub(crate) async fn remove_image(&self, image: &str, force: bool) -> anyhow::Result<()> {
        self.send_empty(
            Method::DELETE,
            &["images", image],
            &[("force", force.to_string())],
        )
        .await
    }

    /// Remove images without tags, or all unused images with `all`.
    pub(crate) async fn prune_images(&self, all: bool) -> anyhow::Result<api::PruneReport> {
        let filters = prune_filters("dangling", if all { "false" } else { "true" });
        self.send_json(
            Method::POST,
            &["images", "prune"],
            &[("filters", filters)],
            None::<&()>,
        )
        .await
    }

    pub(crate) async fn volumes(&self) -> anyhow::Result<Vec<api::Volume>> {
        let volumes: api::Volumes = self.get(&["volumes"], &[]).await?;
        Ok(volumes.volumes.unwrap_or_default())
    }

    pub(crate) async fn create_volume(&self, name: &str, driver: &str) -> anyhow::Result<()> {
        self.send_json::<serde::de::IgnoredAny>(
            Method::POST,
            &["volumes", "create"],
            &[],
            Some(&api::VolumeCreate { name, driver }),
        )
        .await
        .map(drop)
    }

    pub(crate) async fn remove_volume(&self, name: &str, force: bool) -> anyhow::Result<()> {
        self.send_empty(
            Method::DELETE,
            &["volumes", name],
            &[("force", force.to_string())],
        )
        .await
    }

    /// Remove unused volumes: with `all`, all of them, and otherwise only
    /// anonymous ones on Docker Engine 23 and later and all on Podman and earlier
    /// versions of Docker.
    pub(crate) async fn prune_volumes(&self, all: bool) -> anyhow::Result<api::PruneReport> {
        // Docker Engine 23 and later prune only anonymous volumes without the
        // `all` filter, which Podman does not know and always prunes all.
        let query = if all {
            vec![("filters", prune_filters("all", "true"))]
        } else {
            Vec::new()
        };
        self.send_json(Method::POST, &["volumes", "prune"], &query, None::<&()>)
            .await
    }

    pub(crate) async fn networks(&self) -> anyhow::Result<Vec<api::Network>> {
        self.get(&["networks"], &[]).await
    }

    pub(crate) async fn create_network(
        &self,
        name: &str,
        driver: &str,
        internal: bool,
    ) -> anyhow::Result<()> {
        self.send_json::<serde::de::IgnoredAny>(
            Method::POST,
            &["networks", "create"],
            &[],
            Some(&api::NetworkCreate {
                name,
                driver,
                internal,
            }),
        )
        .await
        .map(drop)
    }

    pub(crate) async fn remove_network(&self, network: &str) -> anyhow::Result<()> {
        self.send_empty(Method::DELETE, &["networks", network], &[])
            .await
    }

    pub(crate) async fn prune_networks(&self) -> anyhow::Result<api::PruneReport> {
        self.send_json(Method::POST, &["networks", "prune"], &[], None::<&()>)
            .await
    }

    /// Create an exec instance with a terminal in a running container.
    pub(crate) async fn create_exec(
        &self,
        container: &str,
        user: Option<&str>,
        command: &[String],
    ) -> anyhow::Result<String> {
        let created: api::ExecCreated = self
            .send_json(
                Method::POST,
                &["containers", container, "exec"],
                &[],
                Some(&api::ExecCreate {
                    attach_stdin: true,
                    attach_stdout: true,
                    attach_stderr: true,
                    tty: true,
                    cmd: command,
                    user,
                    env: &["TERM=xterm-256color"],
                }),
            )
            .await?;
        Ok(created.id)
    }

    /// Start an exec instance and take over the connection for its terminal.
    pub(crate) async fn start_exec(&self, exec: &str) -> anyhow::Result<reqwest::Upgraded> {
        let response = self
            .request(Method::POST, &["exec", exec, "start"], &[])
            .header(reqwest::header::CONNECTION, "Upgrade")
            .header(reqwest::header::UPGRADE, "tcp")
            .json(&api::ExecStart {
                detach: false,
                tty: true,
            })
            .send()
            .await
            .context("failed to reach the container engine")?;
        if response.status() != StatusCode::SWITCHING_PROTOCOLS {
            return Err(engine_error(response).await);
        }
        response
            .upgrade()
            .await
            .context("failed to attach to the console")
    }

    pub(crate) async fn resize_exec(&self, exec: &str, cols: u16, rows: u16) -> anyhow::Result<()> {
        self.send_empty(
            Method::POST,
            &["exec", exec, "resize"],
            &[("h", rows.to_string()), ("w", cols.to_string())],
        )
        .await
    }

    pub(crate) async fn inspect_exec(&self, exec: &str) -> anyhow::Result<api::ExecInspect> {
        self.get(&["exec", exec, "json"], &[]).await
    }

    fn request(
        &self,
        method: Method,
        segments: &[&str],
        query: &[(&str, String)],
    ) -> RequestBuilder {
        let mut url = Url::parse(BASE_URL).expect("the base URL is valid");
        url.path_segments_mut()
            .expect("HTTP URLs have path segments")
            .pop_if_empty()
            .extend(segments);
        self.client.request(method, url).query(query)
    }

    /// Send a request and fail with the engine's message if it fails.
    async fn send(&self, request: RequestBuilder) -> anyhow::Result<Response> {
        let response = request
            .timeout(REQUEST_TIMEOUT)
            .send()
            .await
            .context("failed to reach the container engine")?;
        if response.status().is_success() {
            Ok(response)
        } else {
            Err(engine_error(response).await)
        }
    }

    async fn get<T: DeserializeOwned>(
        &self,
        segments: &[&str],
        query: &[(&str, String)],
    ) -> anyhow::Result<T> {
        self.send_json(Method::GET, segments, query, None::<&()>)
            .await
    }

    async fn send_json<T: DeserializeOwned>(
        &self,
        method: Method,
        segments: &[&str],
        query: &[(&str, String)],
        body: Option<&impl Serialize>,
    ) -> anyhow::Result<T> {
        let mut request = self.request(method, segments, query);
        if let Some(body) = body {
            request = request.json(body);
        }
        self.send(request)
            .await?
            .json()
            .await
            .context("the container engine returned an invalid response")
    }

    async fn send_empty(
        &self,
        method: Method,
        segments: &[&str],
        query: &[(&str, String)],
    ) -> anyhow::Result<()> {
        self.send(self.request(method, segments, query)).await?;
        Ok(())
    }
}

/// Turn a failed response into an error with the engine's message.
async fn engine_error(response: Response) -> anyhow::Error {
    let status = response.status();
    match response.json::<api::ErrorResponse>().await {
        Ok(error) => anyhow!("{}", error.message),
        Err(_) => anyhow!("the container engine failed with status {status}"),
    }
}

/// Query of a request for the log output of a container.
fn logs_query(tail: u32, since: Option<String>, follow: bool) -> Vec<(&'static str, String)> {
    let mut query = vec![
        ("stdout", "true".to_owned()),
        ("stderr", "true".to_owned()),
        ("timestamps", "true".to_owned()),
        ("tail", tail.to_string()),
        ("follow", follow.to_string()),
    ];
    if let Some(since) = since {
        query.push(("since", since));
    }
    query
}

/// Encode a single prune filter, such as `{"dangling":["true"]}`.
fn prune_filters(name: &str, value: &str) -> String {
    serde_json::to_string(&HashMap::from([(name, [value])])).expect("filters serialize to JSON")
}
