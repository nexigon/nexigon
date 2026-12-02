//! Compose stacks and the command-line tool of the container engine.
//!
//! [`StackFiles`] stores the definitions of the stacks that the integration
//! deploys, one directory per stack below the stacks directory. A directory holds
//! the definition as `stack.json`, the `compose.yaml` and `.env` files derived
//! from it for Compose, and the digest of the managed configuration applied last.
//! While Compose applies a new definition, `previous.json` keeps the definition
//! that worked before, so that a failed or interrupted deployment restores it.
//! Files and their directory entries are synced as they are written, so that the
//! previous definition is durable before the new one replaces it, even if the
//! device loses power.
//! Only the agent's user can read them, because variables often hold secrets.
//! [`Cli`] runs Compose and pulls images with the engine's command-line tool,
//! which uses the device's registry credentials.

use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::path::Path;
use std::path::PathBuf;
use std::time::Duration;

use anyhow::Context;
use serde::Deserialize;
use serde::Serialize;
use sha2::Digest;
use sha2::Sha256;

use tracing::warn;

use crate::config::DockerEngine;

/// Name of the file holding the definition of a stack.
const DEFINITION_FILE: &str = "stack.json";
/// Name of the Compose file of a stack.
const COMPOSE_FILE: &str = "compose.yaml";
/// Name of the file with the variables of a stack, which Compose reads.
const ENV_FILE: &str = ".env";
/// Name of the file recording the applied managed configuration.
const APPLIED_FILE: &str = "applied.json";
/// Name of the file keeping the definition that a stack used before a
/// replacement that did not succeed yet.
const PREVIOUS_FILE: &str = "previous.json";
/// Prefix of the directories in which new definitions are prepared.
const STAGING_PREFIX: &str = ".staging-";
/// Maximum number of bytes of each output stream of the command-line tool that
/// the agent keeps.
const MAX_OUTPUT_BYTES: usize = 1024 * 1024;
/// Maximum length of a stack name.
const MAX_STACK_NAME_LEN: usize = 63;
/// Time after which an operation that may pull images fails.
const PULL_TIMEOUT: Duration = Duration::from_secs(30 * 60);
/// Time after which any other operation fails.
const OPERATION_TIMEOUT: Duration = Duration::from_secs(5 * 60);
/// Variables of the agent's environment that the command-line tool receives.
///
/// Compose prefers the environment over `.env`, so other variables of the agent
/// must not reach it.
const PASSED_VARIABLES: &[&str] = &[
    "PATH",
    "HOME",
    "USER",
    "XDG_RUNTIME_DIR",
    "XDG_CONFIG_HOME",
    "DOCKER_CONFIG",
    "REGISTRY_AUTH_FILE",
    "CONTAINERS_CONF",
    "PODMAN_COMPOSE_PROVIDER",
    "PODMAN_COMPOSE_WARNING_LOGS",
    "HTTP_PROXY",
    "HTTPS_PROXY",
    "NO_PROXY",
    "http_proxy",
    "https_proxy",
    "no_proxy",
    "SSL_CERT_FILE",
    "SSL_CERT_DIR",
];

/// Definition of a stack that the integration deploys.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct StackDefinition {
    /// Contents of the Compose file.
    pub compose: String,
    /// Variables for interpolation in the Compose file.
    pub env: BTreeMap<String, String>,
}

impl StackDefinition {
    /// Create a definition from a Compose file and its variables, if any.
    pub(crate) fn new<'a, K, V>(
        compose: &str,
        env: impl IntoIterator<Item = (&'a K, &'a V)>,
    ) -> Self
    where
        K: ToString + 'a,
        V: ToString + 'a,
    {
        Self {
            compose: compose.to_owned(),
            env: env
                .into_iter()
                .map(|(name, value)| (name.to_string(), value.to_string()))
                .collect(),
        }
    }

    /// Reject variable names that Compose cannot read from `.env`.
    pub(crate) fn validate(&self) -> Result<(), String> {
        for name in self.env.keys() {
            let mut chars = name.chars();
            let valid = chars
                .next()
                .is_some_and(|first| first.is_ascii_alphabetic() || first == '_')
                && chars.all(|char| char.is_ascii_alphanumeric() || char == '_');
            if !valid {
                return Err(format!("invalid variable name {name:?}"));
            }
        }
        Ok(())
    }

    /// Digest of the definition together with `extra`, such as the desired
    /// state, which identifies an applied configuration.
    pub(crate) fn digest(&self, extra: &str) -> String {
        let mut hasher = Sha256::new();
        hasher.update(
            serde_json::to_vec(&(self, extra)).expect("stack definitions serialize to JSON"),
        );
        hex(&hasher.finalize())
    }
}

/// Managed configuration that the integration applied to a stack.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct Applied {
    /// Digest of the configuration.
    pub digest: String,
    /// Time at which the integration applied it.
    pub applied_at: jiff::Timestamp,
    /// Rollout number of the configuration.
    #[serde(default)]
    pub rollout: u32,
    /// Services whose restart policy keeps their containers running, which a
    /// stack that should run must not lose.
    #[serde(default)]
    pub services: Vec<String>,
}

/// Check that a stack name is a valid Compose project name.
pub(crate) fn check_stack_name(name: &str) -> Result<(), String> {
    let mut chars = name.chars();
    let valid = name.len() <= MAX_STACK_NAME_LEN
        && chars
            .next()
            .is_some_and(|first| first.is_ascii_lowercase() || first.is_ascii_digit())
        && chars.all(|char| {
            char.is_ascii_lowercase() || char.is_ascii_digit() || char == '-' || char == '_'
        });
    if valid {
        Ok(())
    } else {
        Err(format!(
            "invalid stack name {name:?}, expected lowercase letters, digits, dashes, and \
             underscores, starting with a letter or digit"
        ))
    }
}

/// Definitions of the stacks that the integration deploys.
#[derive(Debug, Clone)]
pub(crate) struct StackFiles {
    directory: PathBuf,
}

impl StackFiles {
    pub(crate) fn new(directory: PathBuf) -> Self {
        Self { directory }
    }

    /// Directory of a stack, which is the project directory for Compose.
    pub(crate) fn path(&self, stack: &str) -> PathBuf {
        self.directory.join(stack)
    }

    /// Names of the stacks with a definition.
    pub(crate) async fn names(&self) -> anyhow::Result<Vec<String>> {
        let mut entries = match tokio::fs::read_dir(&self.directory).await {
            Ok(entries) => entries,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
            Err(error) => {
                return Err(error)
                    .with_context(|| format!("failed to read {}", self.directory.display()));
            }
        };
        let mut names = Vec::new();
        while let Some(entry) = entries.next_entry().await? {
            let Ok(name) = entry.file_name().into_string() else {
                continue;
            };
            if check_stack_name(&name).is_ok()
                && tokio::fs::try_exists(entry.path().join(DEFINITION_FILE)).await?
            {
                names.push(name);
            }
        }
        names.sort();
        Ok(names)
    }

    /// Read the definition of a stack, or `None` if the integration did not
    /// deploy it.
    pub(crate) async fn read(&self, stack: &str) -> anyhow::Result<Option<StackDefinition>> {
        let path = self.path(stack).join(DEFINITION_FILE);
        match tokio::fs::read(&path).await {
            Ok(data) => serde_json::from_slice(&data)
                .map(Some)
                .with_context(|| format!("invalid stack definition {}", path.display())),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(error) => Err(error).with_context(|| format!("failed to read {}", path.display())),
        }
    }

    /// Replace the definition of a stack and the files that Compose reads.
    ///
    /// The definition that the stack used before stays on disk until
    /// [`commit`](Self::commit) or [`rollback`](Self::rollback), so that
    /// [`recover`](Self::recover) restores it if the agent stops in between.
    /// Each file is replaced atomically. The definition is written last, so that
    /// an interrupted write is repeated when the stack is applied next.
    pub(crate) async fn replace(
        &self,
        stack: &str,
        definition: &StackDefinition,
    ) -> anyhow::Result<()> {
        let directory = self.path(stack);
        let previous = directory.join(PREVIOUS_FILE);
        // A definition kept by an unfinished replacement is the one that worked.
        if !tokio::fs::try_exists(&previous).await?
            && let Some(current) = self.read(stack).await?
        {
            write_atomic(
                &previous,
                &serde_json::to_vec_pretty(&current).expect("stack definitions serialize to JSON"),
            )
            .await?;
        }
        write_definition(&directory, definition).await
    }

    /// Keep the definition of the last replacement, which Compose applied.
    pub(crate) async fn commit(&self, stack: &str) -> anyhow::Result<()> {
        remove_file(&self.path(stack).join(PREVIOUS_FILE)).await
    }

    /// Restore the definition from before the last replacement, which Compose
    /// failed to apply. A new stack keeps its definition, because Compose may
    /// have created some of its containers.
    pub(crate) async fn rollback(&self, stack: &str) -> anyhow::Result<()> {
        let directory = self.path(stack);
        let path = directory.join(PREVIOUS_FILE);
        let data = match tokio::fs::read(&path).await {
            Ok(data) => data,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
            Err(error) => {
                return Err(error).with_context(|| format!("failed to read {}", path.display()));
            }
        };
        let previous: StackDefinition = serde_json::from_slice(&data)
            .with_context(|| format!("invalid stack definition {}", path.display()))?;
        write_definition(&directory, &previous).await?;
        remove_file(&path).await
    }

    /// Clean up after an agent that stopped while it deployed stacks: restore
    /// the definitions of unfinished replacements and remove staging
    /// directories. Returns the names of the restored stacks.
    pub(crate) async fn recover(&self) -> anyhow::Result<Vec<String>> {
        let mut entries = match tokio::fs::read_dir(&self.directory).await {
            Ok(entries) => entries,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
            Err(error) => {
                return Err(error)
                    .with_context(|| format!("failed to read {}", self.directory.display()));
            }
        };
        let mut restored = Vec::new();
        while let Some(entry) = entries.next_entry().await? {
            let Ok(name) = entry.file_name().into_string() else {
                continue;
            };
            if name.starts_with(STAGING_PREFIX) {
                self.remove_directory(&entry.path()).await?;
            } else if check_stack_name(&name).is_ok()
                && tokio::fs::try_exists(entry.path().join(PREVIOUS_FILE)).await?
            {
                self.rollback(&name).await?;
                restored.push(name);
            }
        }
        restored.sort();
        Ok(restored)
    }

    /// Prepare a definition before it replaces the stack's files: validate it
    /// with Compose and, with `pull`, pull the images of all services.
    ///
    /// Preparing happens in a directory of its own, so that it neither changes
    /// the stack nor needs the device lock, and an invalid definition does not
    /// replace a working one.
    pub(crate) async fn prepare(
        &self,
        cli: &Cli,
        stack: &str,
        definition: &StackDefinition,
        pull: bool,
    ) -> anyhow::Result<()> {
        tokio::fs::create_dir_all(&self.directory)
            .await
            .with_context(|| format!("failed to create {}", self.directory.display()))?;
        let staging = tempfile::Builder::new()
            .prefix(STAGING_PREFIX)
            .tempdir_in(&self.directory)
            .context("failed to create a staging directory")?;
        write_definition(staging.path(), definition).await?;
        cli.compose(stack, Some(staging.path()), ComposeOperation::Config)
            .await
            .context("invalid Compose file")?;
        if pull {
            cli.compose(stack, Some(staging.path()), ComposeOperation::Pull)
                .await?;
        }
        Ok(())
    }

    /// Remove the files of a stack.
    pub(crate) async fn remove(&self, stack: &str) -> anyhow::Result<()> {
        self.remove_directory(&self.path(stack)).await
    }

    async fn remove_directory(&self, directory: &Path) -> anyhow::Result<()> {
        match tokio::fs::remove_dir_all(directory).await {
            Err(error) if error.kind() != std::io::ErrorKind::NotFound => {
                Err(error).with_context(|| format!("failed to remove {}", directory.display()))
            }
            _ => Ok(()),
        }
    }

    /// Managed configuration applied last, if any.
    ///
    /// An unreadable record counts as none, so that the configuration is applied
    /// again.
    pub(crate) async fn applied(&self, stack: &str) -> Option<Applied> {
        let path = self.path(stack).join(APPLIED_FILE);
        let data = match tokio::fs::read(&path).await {
            Ok(data) => data,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return None,
            Err(error) => {
                warn!(path = %path.display(), %error, "failed to read the applied configuration");
                return None;
            }
        };
        serde_json::from_slice(&data)
            .inspect_err(|error| {
                warn!(path = %path.display(), %error, "invalid record of the applied configuration");
            })
            .ok()
    }

    /// Record the applied managed configuration, or forget it.
    pub(crate) async fn set_applied(
        &self,
        stack: &str,
        applied: Option<&Applied>,
    ) -> anyhow::Result<()> {
        let path = self.path(stack).join(APPLIED_FILE);
        match applied {
            Some(applied) => {
                let data = serde_json::to_vec(applied).expect("applied records serialize to JSON");
                write_atomic(&path, &data).await
            }
            None => remove_file(&path).await,
        }
    }
}

/// Command-line tool of the container engine.
#[derive(Debug, Clone)]
pub(crate) struct Cli {
    engine: DockerEngine,
    /// URL of the configured engine's socket.
    host: String,
}

/// Compose operation on a stack.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ComposeOperation {
    /// Create and start the containers, pulling missing images.
    Up,
    /// Create the containers without starting them.
    Create,
    Start,
    Stop,
    Restart,
    /// Pull the images of the services, including images that exist already.
    Pull,
    /// Remove the containers and networks.
    Down,
    /// Validate the Compose file.
    Config,
}

impl ComposeOperation {
    fn args(self) -> &'static [&'static str] {
        match self {
            Self::Up => &["up", "--detach", "--remove-orphans"],
            Self::Create => &["up", "--no-start", "--remove-orphans"],
            Self::Start => &["start"],
            Self::Stop => &["stop"],
            Self::Restart => &["restart"],
            Self::Pull => &["pull"],
            Self::Down => &["down", "--remove-orphans"],
            Self::Config => &["config", "--quiet"],
        }
    }

    fn timeout(self) -> Duration {
        match self {
            Self::Up | Self::Create | Self::Pull => PULL_TIMEOUT,
            _ => OPERATION_TIMEOUT,
        }
    }
}

impl Cli {
    pub(crate) fn new(engine: &DockerEngine, socket: &Path) -> Self {
        Self {
            engine: engine.clone(),
            host: format!("unix://{}", socket.display()),
        }
    }

    /// Pull an image with the device's registry credentials.
    pub(crate) async fn pull(&self, image: &str) -> anyhow::Result<()> {
        self.run(&["pull", image], None, PULL_TIMEOUT).await
    }

    /// Run a Compose operation on a stack.
    ///
    /// With `directory`, Compose reads the stack's files from it. Without it,
    /// Compose finds the containers of the stack by their project label.
    pub(crate) async fn compose(
        &self,
        stack: &str,
        directory: Option<&Path>,
        operation: ComposeOperation,
    ) -> anyhow::Result<()> {
        self.compose_services(stack, directory, operation, &[])
            .await
    }

    /// Run a Compose operation on some services of a stack, or on all of them
    /// if `services` is empty. Starting services does not start their
    /// dependencies.
    pub(crate) async fn compose_services(
        &self,
        stack: &str,
        directory: Option<&Path>,
        operation: ComposeOperation,
        services: &[String],
    ) -> anyhow::Result<()> {
        let compose_file;
        let mut args = vec!["compose", "--project-name", stack];
        if let Some(directory) = directory {
            // The project directory is the Compose file's directory, which is
            // also where Compose reads `.env`.
            compose_file = directory.join(COMPOSE_FILE);
            args.extend(["--file", path_str(&compose_file)?]);
        }
        args.extend(operation.args());
        if !services.is_empty() && operation == ComposeOperation::Up {
            args.push("--no-deps");
        }
        args.extend(services.iter().map(String::as_str));
        self.run(&args, directory, operation.timeout()).await
    }

    /// Run the command-line tool.
    ///
    /// The tool runs in a process group of its own, which is killed with its
    /// providers if it does not finish within `timeout`. The agent discards the
    /// standard output and keeps the last [`MAX_OUTPUT_BYTES`] of the standard
    /// error for the error message.
    async fn run(
        &self,
        args: &[&str],
        directory: Option<&Path>,
        timeout: Duration,
    ) -> anyhow::Result<()> {
        let program = match self.engine {
            DockerEngine::Docker => "docker",
            DockerEngine::Podman => "podman",
        };
        let mut command = tokio::process::Command::new(program);
        command
            .args(args)
            .env_clear()
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::piped())
            .kill_on_drop(true);
        for name in PASSED_VARIABLES {
            if let Some(value) = std::env::var_os(name) {
                command.env(name, value);
            }
        }
        // Podman reads `CONTAINER_HOST`, and Compose providers that Podman runs
        // read `DOCKER_HOST`.
        command.env("DOCKER_HOST", &self.host);
        if matches!(self.engine, DockerEngine::Podman) {
            command.env("CONTAINER_HOST", &self.host);
        }
        if let Some(directory) = directory {
            command.current_dir(directory);
        }
        #[cfg(unix)]
        command.process_group(0);
        let display = format!("{program} {}", args.join(" "));
        let mut child = command
            .spawn()
            .with_context(|| format!("failed to run {program}"))?;
        let stderr = child.stderr.take().expect("stderr is piped");
        let finished = tokio::time::timeout(timeout, async {
            tokio::try_join!(read_bounded(stderr), async {
                child.wait().await.map_err(anyhow::Error::from)
            },)
        })
        .await;
        let Ok(finished) = finished else {
            #[cfg(unix)]
            if let Some(pid) = child.id().and_then(|pid| i32::try_from(pid).ok()) {
                let _ = nix::sys::signal::killpg(
                    nix::unistd::Pid::from_raw(pid),
                    nix::sys::signal::Signal::SIGKILL,
                );
            }
            let _ = child.kill().await;
            anyhow::bail!(
                "`{display}` did not finish within {} seconds",
                timeout.as_secs()
            );
        };
        let (stderr, status) = finished.with_context(|| format!("failed to run {program}"))?;
        if !status.success() {
            let stderr = String::from_utf8_lossy(&stderr);
            let tail = stderr.trim().lines().rev().take(5).collect::<Vec<_>>();
            let tail = tail.into_iter().rev().collect::<Vec<_>>().join("\n");
            anyhow::bail!("`{display}` failed ({status}): {tail}");
        }
        Ok(())
    }
}

/// Read an output stream to its end, keeping its last [`MAX_OUTPUT_BYTES`].
async fn read_bounded(mut stream: impl tokio::io::AsyncRead + Unpin) -> anyhow::Result<Vec<u8>> {
    let mut kept = Vec::new();
    let mut buffer = [0; 8192];
    loop {
        let read = tokio::io::AsyncReadExt::read(&mut stream, &mut buffer).await?;
        if read == 0 {
            return Ok(kept);
        }
        kept.extend_from_slice(&buffer[..read]);
        if kept.len() > MAX_OUTPUT_BYTES {
            kept.drain(..kept.len() - MAX_OUTPUT_BYTES);
        }
    }
}

/// Write the definition of a stack and the files that Compose reads to a
/// directory that only the agent's user can access.
async fn write_definition(directory: &Path, definition: &StackDefinition) -> anyhow::Result<()> {
    if !tokio::fs::try_exists(directory).await? {
        tokio::fs::create_dir_all(directory)
            .await
            .with_context(|| format!("failed to create {}", directory.display()))?;
        if let Some(parent) = directory.parent() {
            sync_directory(parent.to_owned()).await?;
        }
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        tokio::fs::set_permissions(directory, std::fs::Permissions::from_mode(0o700))
            .await
            .with_context(|| format!("failed to restrict {}", directory.display()))?;
    }
    write_atomic(&directory.join(COMPOSE_FILE), definition.compose.as_bytes()).await?;
    write_atomic(
        &directory.join(ENV_FILE),
        env_file(&definition.env).as_bytes(),
    )
    .await?;
    write_atomic(
        &directory.join(DEFINITION_FILE),
        &serde_json::to_vec_pretty(definition).expect("stack definitions serialize to JSON"),
    )
    .await
}

/// Render variables as a `.env` file.
///
/// Values are quoted literally with single quotes, unless they contain single
/// quotes or line breaks, which double quotes escape. Within double quotes,
/// Compose interpolates variables, so `$` is escaped as well.
fn env_file(env: &BTreeMap<String, String>) -> String {
    let mut file = String::new();
    for (name, value) in env {
        if value.contains(['\'', '\n', '\r']) {
            let escaped = value
                .replace('\\', "\\\\")
                .replace('"', "\\\"")
                .replace('$', "$$")
                .replace('\n', "\\n")
                .replace('\r', "\\r");
            writeln!(file, "{name}=\"{escaped}\"").expect("writing to a string succeeds");
        } else {
            writeln!(file, "{name}='{value}'").expect("writing to a string succeeds");
        }
    }
    file
}

/// Write a file by persisting a temporary file, so that readers never see a
/// partial file, and sync it and its directory entry. Temporary files are only
/// readable by the agent's user.
async fn write_atomic(path: &Path, data: &[u8]) -> anyhow::Result<()> {
    let path = path.to_owned();
    let data = data.to_owned();
    tokio::task::spawn_blocking(move || {
        let directory = path.parent().expect("stack files have a directory");
        let mut temporary = tempfile::Builder::new()
            .prefix(".tmp-")
            .tempfile_in(directory)
            .with_context(|| format!("failed to write {}", path.display()))?;
        std::io::Write::write_all(&mut temporary, &data)
            .with_context(|| format!("failed to write {}", path.display()))?;
        temporary
            .as_file()
            .sync_all()
            .with_context(|| format!("failed to sync {}", path.display()))?;
        temporary
            .persist(&path)
            .map_err(|error| error.error)
            .with_context(|| format!("failed to write {}", path.display()))?;
        sync_directory_blocking(directory)
    })
    .await
    .context("failed to write a stack file")?
}

/// Sync a directory, so that the entries created or removed in it are durable.
async fn sync_directory(directory: PathBuf) -> anyhow::Result<()> {
    tokio::task::spawn_blocking(move || sync_directory_blocking(&directory))
        .await
        .context("failed to sync a stack directory")?
}

fn sync_directory_blocking(directory: &Path) -> anyhow::Result<()> {
    #[cfg(unix)]
    std::fs::File::open(directory)
        .and_then(|directory| directory.sync_all())
        .with_context(|| format!("failed to sync {}", directory.display()))?;
    #[cfg(not(unix))]
    let _ = directory;
    Ok(())
}

/// Remove a file unless it does not exist, and sync its directory.
async fn remove_file(path: &Path) -> anyhow::Result<()> {
    match tokio::fs::remove_file(path).await {
        Ok(()) => {
            let directory = path.parent().expect("stack files have a directory");
            sync_directory(directory.to_owned()).await
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(error).with_context(|| format!("failed to remove {}", path.display())),
    }
}

fn path_str(path: &Path) -> anyhow::Result<&str> {
    path.to_str()
        .with_context(|| format!("path {} is no valid UTF-8", path.display()))
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().fold(String::new(), |mut hex, byte| {
        write!(hex, "{byte:02x}").expect("writing to a string succeeds");
        hex
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Stack names follow Compose project names.
    #[test]
    fn stack_names_follow_compose() {
        for name in ["web", "my-app_2", "0day"] {
            assert!(check_stack_name(name).is_ok(), "{name}");
        }
        for name in ["", "Web", "-web", "_web", "a/b", "a.b", &"a".repeat(64)] {
            assert!(check_stack_name(name).is_err(), "{name}");
        }
    }

    /// Written stacks can be read and listed, and removing them forgets them.
    /// Variables are quoted so that Compose reads them unchanged.
    #[tokio::test]
    async fn stack_files_round_trip() {
        let directory = tempfile::tempdir().unwrap();
        let files = StackFiles::new(directory.path().join("stacks"));
        assert!(files.names().await.unwrap().is_empty());
        let definition = StackDefinition {
            compose: "services: {}\n".to_owned(),
            env: BTreeMap::from([
                ("PLAIN".to_owned(), "a $b \"c\"".to_owned()),
                ("QUOTE".to_owned(), "it's $X\nfine\\".to_owned()),
            ]),
        };
        files.replace("web", &definition).await.unwrap();
        assert_eq!(files.names().await.unwrap(), ["web"]);
        assert_eq!(files.read("web").await.unwrap(), Some(definition.clone()));
        let compose = std::fs::read_to_string(files.path("web").join(COMPOSE_FILE)).unwrap();
        assert_eq!(compose, definition.compose);
        let env = std::fs::read_to_string(files.path("web").join(ENV_FILE)).unwrap();
        assert_eq!(env, "PLAIN='a $b \"c\"'\nQUOTE=\"it's $$X\\nfine\\\\\"\n");

        let applied = Applied {
            digest: "abc".to_owned(),
            applied_at: jiff::Timestamp::now(),
            rollout: 1,
            services: vec!["web".to_owned()],
        };
        files.set_applied("web", Some(&applied)).await.unwrap();
        assert_eq!(files.applied("web").await, Some(applied));
        files.set_applied("web", None).await.unwrap();
        assert_eq!(files.applied("web").await, None);

        files.remove("web").await.unwrap();
        assert!(files.names().await.unwrap().is_empty());
        assert_eq!(files.read("web").await.unwrap(), None);
    }

    /// A failed or interrupted replacement restores the definition from before,
    /// and a successful one forgets it.
    #[tokio::test]
    async fn replacements_roll_back() {
        let directory = tempfile::tempdir().unwrap();
        let files = StackFiles::new(directory.path().join("stacks"));
        let definition = |compose: &str| StackDefinition::new::<String, String>(compose, []);
        files.replace("web", &definition("first")).await.unwrap();
        files.rollback("web").await.unwrap();
        assert_eq!(files.read("web").await.unwrap(), Some(definition("first")));

        files.replace("web", &definition("second")).await.unwrap();
        files.rollback("web").await.unwrap();
        assert_eq!(files.read("web").await.unwrap(), Some(definition("first")));

        files.replace("web", &definition("second")).await.unwrap();
        files.commit("web").await.unwrap();
        files.rollback("web").await.unwrap();
        assert_eq!(files.read("web").await.unwrap(), Some(definition("second")));

        // An interrupted replacement followed by another one keeps the
        // definition that worked.
        files.replace("web", &definition("third")).await.unwrap();
        files.replace("web", &definition("fourth")).await.unwrap();
        std::fs::create_dir(directory.path().join("stacks/.staging-x")).unwrap();
        assert_eq!(files.recover().await.unwrap(), ["web"]);
        assert_eq!(files.read("web").await.unwrap(), Some(definition("second")));
        assert!(!directory.path().join("stacks/.staging-x").exists());
        assert!(files.recover().await.unwrap().is_empty());
    }
}
