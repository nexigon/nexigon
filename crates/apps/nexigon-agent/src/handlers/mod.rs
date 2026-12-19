//! Register built-in and external device commands.
//!
//! The registry checks definitions before publishing a manifest.
//! Interactive channels and operation steps share the same invocation path.

use std::collections::BTreeMap;
use std::collections::HashMap;
use std::ffi::OsString;
use std::fs::File;
use std::io::Read;
use std::path::Path;
use std::path::PathBuf;
use std::sync::Arc;

use anyhow::Context;
use futures::future::BoxFuture;
use nexigon_agent_protocol::MAX_COMMAND_RUNTIME;
use nexigon_api::types::devices::DeviceCommandDoneData;
use nexigon_api::types::devices::DeviceCommandInvokeData;
use nexigon_api::types::devices::DeviceCommandStatus;
use nexigon_api::types::properties::DeviceCommandDescriptor;
use nexigon_api::types::properties::DeviceCommandManifest;
use nexigon_api::types::properties::DeviceCommandStream;
use tokio_util::sync::CancellationToken;
use tracing::info;
use tracing::warn;

use crate::config::CommandDefinition;

mod channel;
mod filesystem;
mod output;
mod process;
mod schema;

use channel::CommandFrameWriter;
pub(crate) use channel::CommandItemSink;
pub use channel::handle_handler_channel;
pub(crate) use channel::handle_handler_channel_with_cancellation;
use filesystem::open_command_directory;
use filesystem::open_command_file;
use filesystem::resolve_trusted_executable;
use process::execute_external_command;
pub(crate) use process::kill_command_process_group;
use schema::CompiledCommandSchema;

const DEFAULT_COMMAND_TIMEOUT: u64 = 30;
const MAX_COMMAND_DEFINITION_BYTES: usize = 256 * 1024;
const MAX_COMMAND_REGISTRY_BYTES: usize = 16 * 1024 * 1024;
const MAX_COMMAND_MANIFEST_BYTES: usize = 4 * 1024 * 1024;
const MAX_COMMAND_NAME_BYTES: usize = 128;
const MAX_COMMAND_HANDLER_PARTS: usize = 64;
const MAX_COMMAND_HANDLER_BYTES: usize = 16 * 1024;

/// Registry of loaded command definitions and commands built into the agent.
#[derive(Default)]
pub struct CommandRegistry {
    commands: BTreeMap<String, Command>,
}

enum Command {
    #[allow(dead_code, reason = "only integrations register built-in commands")]
    Builtin(BuiltinCommand),
    External(LoadedCommand),
}

type CommandResult = Result<Option<serde_json::Value>, String>;

/// Handler of a command implemented by the agent itself.
///
/// The handler receives the input of the command and returns its output, if
/// any, or an error message if the command fails. An item sink is available
/// when the descriptor advertises a stream and the interactive caller requests it.
type BuiltinHandler = Arc<
    dyn for<'a, 'writer> Fn(
            serde_json::Value,
            Option<CommandItemSink<'a, 'writer>>,
        ) -> BoxFuture<'a, CommandResult>
        + Send
        + Sync,
>;

/// Command implemented by the agent itself.
struct BuiltinCommand {
    descriptor: DeviceCommandDescriptor,
    handler: BuiltinHandler,
}

impl BuiltinCommand {
    /// Run the command, which fails if it does not finish within its timeout
    /// or the invocation is cancelled.
    async fn invoke(
        &self,
        request: &DeviceCommandInvokeData,
        items: Option<CommandItemSink<'_, '_>>,
        cancellation: &CancellationToken,
    ) -> DeviceCommandDoneData {
        let started = std::time::Instant::now();
        let input = request.input.clone().into();
        let timeout = bounded_command_timeout(request.timeout_secs.map(u64::from), None);
        let invocation = async {
            tokio::time::timeout(timeout, (self.handler)(input, items))
                .await
                .unwrap_or_else(|_| {
                    Err(format!(
                        "the command did not finish within {} seconds; a change that it started \
                         continues, and the device reports its result",
                        timeout.as_secs()
                    ))
                })
        };
        let result = tokio::select! {
            result = invocation => result,
            () = cancellation.cancelled() => Err("the agent is stopping".to_owned()),
        };
        command_done(result, Vec::new(), started.elapsed())
    }
}

/// Keep success and failure mutually exclusive until encoding the response.
fn command_done(
    result: CommandResult,
    log_tail: Vec<String>,
    elapsed: std::time::Duration,
) -> DeviceCommandDoneData {
    let (status, output, error) = match result {
        Ok(output) => (DeviceCommandStatus::Ok, output.map(Into::into), None),
        Err(error) => (DeviceCommandStatus::Error, None, Some(error.into())),
    };
    DeviceCommandDoneData {
        status,
        output,
        error,
        log_tail: log_tail.into_iter().map(Into::into).collect(),
        duration_ms: u64::try_from(elapsed.as_millis()).unwrap_or(u64::MAX),
    }
}

struct LoadedCommand {
    definition: CommandDefinition,
    executable: PathBuf,
    input_schema: Option<CompiledCommandSchema>,
    output_schema: Option<CompiledCommandSchema>,
    item_schema: Option<CompiledCommandSchema>,
}

impl CommandRegistry {
    /// Load valid external command definitions from TOML files in the given directory.
    ///
    /// Invalid individual definitions are logged and skipped. Errors that affect the
    /// directory or the complete registry are returned to the caller.
    #[tracing::instrument(level = "debug", skip_all, fields(directory = %directory.display()))]
    pub fn load_external(directory: &Path) -> anyhow::Result<Self> {
        let mut commands = BTreeMap::new();
        let Some((resolved_directory, names)) = open_command_directory(directory)? else {
            info!(
                ?directory,
                "commands directory does not exist, no commands loaded"
            );
            return Ok(Self { commands });
        };
        let mut loaded_from = HashMap::new();
        let mut registry_bytes = 0usize;

        for name in names {
            let path = directory.join(&name);
            let (command, command_bytes) =
                match load_external_command(&resolved_directory, &name, &path) {
                    Ok(command) => command,
                    Err(error) => {
                        warn!(?path, error = ?error, "skipping invalid command definition");
                        continue;
                    }
                };
            add_registry_bytes(&mut registry_bytes, command_bytes)?;

            let command_name = command.definition.command.name.clone();
            if let Some(previous) = loaded_from.get(&command_name) {
                warn!(
                    name = %command_name,
                    ?path,
                    previous = ?previous,
                    "skipping duplicate command definition"
                );
                continue;
            }
            info!(name = %command_name, ?path, "loaded command");
            loaded_from.insert(command_name.clone(), path);
            commands.insert(command_name.into(), Command::External(command));
        }

        let registry = Self { commands };
        validate_manifest_size(&registry.manifest())?;
        info!(count = registry.commands.len(), "loaded external commands");
        Ok(registry)
    }

    /// Wake an integration on demand, coalescing requests during a check.
    #[cfg(any(
        all(test, unix),
        feature = "firewall",
        feature = "rugix-apps",
        feature = "system-updates",
        all(target_os = "linux", feature = "system-runtime")
    ))]
    pub(crate) fn register_notification(
        &mut self,
        descriptor: DeviceCommandDescriptor,
        requested: Arc<tokio::sync::Notify>,
    ) {
        self.register_builtin(
            descriptor,
            Arc::new(move |_, _| {
                requested.notify_one();
                Box::pin(async { Ok(None) })
            }),
        );
    }

    /// Register a command implemented by the agent.
    ///
    /// A built-in command replaces an external command with the same name.
    #[allow(dead_code, reason = "only integrations register built-in commands")]
    pub(crate) fn register_builtin(
        &mut self,
        descriptor: DeviceCommandDescriptor,
        handler: BuiltinHandler,
    ) {
        let name = descriptor.name.to_string();
        let command = Command::Builtin(BuiltinCommand {
            descriptor,
            handler,
        });
        if let Some(Command::External(_)) = self.commands.insert(name.clone(), command) {
            warn!(%name, "built-in command replaces an external command definition");
        }
    }

    /// Get the definition of an external command by name.
    pub fn get(&self, name: &str) -> Option<&CommandDefinition> {
        self.get_loaded(name).map(|command| &command.definition)
    }

    fn get_loaded(&self, name: &str) -> Option<&LoadedCommand> {
        match self.commands.get(name)? {
            Command::External(command) => Some(command),
            Command::Builtin(_) => None,
        }
    }

    /// Build the capability manifest in command name order.
    pub fn manifest(&self) -> DeviceCommandManifest {
        let commands = self
            .commands
            .values()
            .map(|command| match command {
                Command::Builtin(builtin) => builtin.descriptor.clone(),
                Command::External(external) => external.descriptor(),
            })
            .collect::<Vec<_>>();
        DeviceCommandManifest {
            commands: commands.into(),
        }
    }
}

impl LoadedCommand {
    fn descriptor(&self) -> DeviceCommandDescriptor {
        DeviceCommandDescriptor {
            name: self.definition.command.name.clone(),
            description: self.definition.command.description.clone(),
            category: self.definition.command.category.clone(),
            input: (self
                .input_schema
                .as_ref()
                .map(|schema| schema.value.clone()))
            .map(Into::into),
            output: (self
                .output_schema
                .as_ref()
                .map(|schema| schema.value.clone()))
            .map(Into::into),
            stream: self
                .definition
                .stream
                .as_ref()
                .map(|_| DeviceCommandStream {
                    item_schema: self
                        .item_schema
                        .as_ref()
                        .map(|schema| schema.value.clone().into()),
                }),
        }
    }
}

/// Load and validate one external command definition.
fn load_external_command(
    resolved_commands_directory: &Path,
    definition_name: &OsString,
    definition_path: &Path,
) -> anyhow::Result<(LoadedCommand, usize)> {
    let mut file = open_command_file(resolved_commands_directory, definition_name)
        .with_context(|| format!("failed to securely open {}", definition_path.display()))?;
    let content = read_bounded_definition(&mut file)
        .with_context(|| format!("failed to read {}", definition_path.display()))?;
    let definition: CommandDefinition = toml::from_str(&content)
        .with_context(|| format!("failed to parse {}", definition_path.display()))?;
    validate_command_definition(&definition)
        .with_context(|| format!("invalid command definition {}", definition_path.display()))?;
    let executable =
        resolve_trusted_executable(&definition.exec.handler[0], resolved_commands_directory)
            .with_context(|| {
                format!(
                    "invalid command executable in {}",
                    definition_path.display()
                )
            })?;
    let input_schema = CompiledCommandSchema::compile(
        definition.input.as_ref().map(|block| block.schema.as_ref()),
        "input",
        definition_path,
    )?;
    let output_schema = CompiledCommandSchema::compile(
        definition
            .output
            .as_ref()
            .map(|block| block.schema.as_ref()),
        "output",
        definition_path,
    )?;
    let item_schema = CompiledCommandSchema::compile(
        definition
            .stream
            .as_ref()
            .and_then(|stream| stream.schema.as_deref()),
        "stream item",
        definition_path,
    )?;
    let schema_bytes = [&input_schema, &output_schema, &item_schema]
        .into_iter()
        .flatten()
        .map(|schema| schema.expanded_bytes)
        .sum::<usize>();
    let command_bytes = content.len() + schema_bytes;
    Ok((
        LoadedCommand {
            definition,
            executable,
            input_schema,
            output_schema,
            item_schema,
        },
        command_bytes,
    ))
}

fn add_registry_bytes(total: &mut usize, additional: usize) -> anyhow::Result<()> {
    *total = total
        .checked_add(additional)
        .context("command registry byte count overflow")?;
    if *total > MAX_COMMAND_REGISTRY_BYTES {
        anyhow::bail!(
            "command registry exceeds the {MAX_COMMAND_REGISTRY_BYTES} aggregate byte limit"
        );
    }
    Ok(())
}

fn validate_manifest_size(manifest: &DeviceCommandManifest) -> anyhow::Result<()> {
    let bytes = serde_json::to_vec(manifest).context("failed to serialize command manifest")?;
    if bytes.len() > MAX_COMMAND_MANIFEST_BYTES {
        anyhow::bail!(
            "command manifest exceeds the {MAX_COMMAND_MANIFEST_BYTES} serialized byte limit"
        );
    }
    Ok(())
}

fn read_bounded_definition(file: &mut File) -> anyhow::Result<String> {
    let mut bytes = Vec::new();
    file.take((MAX_COMMAND_DEFINITION_BYTES + 1) as u64)
        .read_to_end(&mut bytes)?;
    if bytes.len() > MAX_COMMAND_DEFINITION_BYTES {
        anyhow::bail!("command definition exceeds the {MAX_COMMAND_DEFINITION_BYTES} byte limit");
    }
    String::from_utf8(bytes).context("command definition is not UTF-8")
}

fn validate_command_definition(definition: &CommandDefinition) -> anyhow::Result<()> {
    validate_command_name(&definition.command.name)?;
    if definition.exec.handler.is_empty()
        || definition.exec.handler.len() > MAX_COMMAND_HANDLER_PARTS
    {
        anyhow::bail!("command handler must contain 1 to {MAX_COMMAND_HANDLER_PARTS} parts");
    }
    if definition.exec.handler[0].is_empty() {
        anyhow::bail!("command handler program must not be empty");
    }
    let mut total_bytes = 0usize;
    for part in &definition.exec.handler {
        if part.as_bytes().contains(&0) {
            anyhow::bail!("command handler contains a NUL byte");
        }
        total_bytes = total_bytes
            .checked_add(part.len())
            .context("command handler byte count overflow")?;
    }
    if total_bytes > MAX_COMMAND_HANDLER_BYTES {
        anyhow::bail!("command handler exceeds the {MAX_COMMAND_HANDLER_BYTES} byte limit");
    }
    Ok(())
}

fn validate_command_name(name: &str) -> anyhow::Result<()> {
    if name.is_empty() || name.len() > MAX_COMMAND_NAME_BYTES {
        anyhow::bail!("command name must contain 1 to {MAX_COMMAND_NAME_BYTES} bytes");
    }
    if !name
        .bytes()
        .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'_' | b'-'))
    {
        anyhow::bail!("command name contains unsupported characters");
    }
    Ok(())
}

/// Invoke a registered command without an interactive handler channel.
pub async fn invoke_registered_command(
    registry: &CommandRegistry,
    request: DeviceCommandInvokeData,
) -> DeviceCommandDoneData {
    invoke_registered_command_with_cancellation(registry, request, &CancellationToken::new()).await
}

/// Invoke a registered command and reap its subprocess before cancellation returns.
pub(crate) async fn invoke_registered_command_with_cancellation(
    registry: &CommandRegistry,
    request: DeviceCommandInvokeData,
    cancellation: &CancellationToken,
) -> DeviceCommandDoneData {
    match invoke_command(registry, &request, None, cancellation).await {
        Ok(done) => done,
        Err(error) => {
            warn!(command = %request.command, ?error, "command execution failed");
            failed_command("failed to execute command")
        }
    }
}

async fn invoke_command(
    registry: &CommandRegistry,
    request: &DeviceCommandInvokeData,
    frame_writer: Option<&CommandFrameWriter<'_>>,
    cancellation: &CancellationToken,
) -> anyhow::Result<DeviceCommandDoneData> {
    if validate_command_name(&request.command).is_err() {
        return Ok(failed_command("invalid command name"));
    }
    if cancellation.is_cancelled() {
        anyhow::bail!("command execution cancelled");
    }
    match registry.commands.get(&*request.command) {
        Some(Command::Builtin(builtin)) => {
            let items = CommandItemSink::for_invocation(
                frame_writer,
                request,
                builtin.descriptor.stream.is_some(),
            );
            Ok(builtin.invoke(request, items, cancellation).await)
        }
        Some(Command::External(command)) => {
            execute_external_command(command, request, frame_writer, cancellation).await
        }
        None => Ok(failed_command("command not found")),
    }
}

fn failed_command(message: &str) -> DeviceCommandDoneData {
    command_done(
        Err(message.to_owned()),
        Vec::new(),
        std::time::Duration::ZERO,
    )
}

fn bounded_command_timeout(requested: Option<u64>, configured: Option<u64>) -> std::time::Duration {
    std::time::Duration::from_secs(requested.or(configured).unwrap_or(DEFAULT_COMMAND_TIMEOUT))
        .min(MAX_COMMAND_RUNTIME)
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;
    #[cfg(unix)]
    use std::sync::OnceLock;
    #[cfg(unix)]
    use std::time::Duration;

    #[cfg(unix)]
    use super::filesystem::resolve_handler_program;
    #[cfg(unix)]
    use super::filesystem::validate_trusted_owner;
    #[cfg(unix)]
    use super::schema::MAX_COMMAND_INSTANCE_NODES;
    use super::schema::MAX_COMMAND_SCHEMA_BYTES;
    use super::schema::MAX_COMMAND_SCHEMA_WORK;
    use super::*;
    use nexigon_api::types::devices::DeviceCommandInvokeData;
    use nexigon_api::types::devices::DeviceCommandStatus;
    use serde_json::json;
    use tempfile::TempDir;

    fn write_command_definition(
        directory: &Path,
        filename: &str,
        name: &str,
        handler: &[String],
        input_schema: Option<&str>,
        output_schema: Option<&str>,
    ) -> PathBuf {
        write_command_definition_with_description(
            directory,
            filename,
            name,
            None,
            handler,
            input_schema,
            output_schema,
        )
    }

    fn write_command_definition_with_description(
        directory: &Path,
        filename: &str,
        name: &str,
        description: Option<&str>,
        handler: &[String],
        input_schema: Option<&str>,
        output_schema: Option<&str>,
    ) -> PathBuf {
        let mut content = format!(
            "[command]\nname = {}\n",
            serde_json::to_string(name).unwrap()
        );
        if let Some(description) = description {
            content.push_str(&format!(
                "description = {}\n",
                serde_json::to_string(description).unwrap()
            ));
        }
        if let Some(schema) = input_schema {
            content.push_str(&format!(
                "\n[input]\nschema = {}\n",
                serde_json::to_string(schema).unwrap()
            ));
        }
        if let Some(schema) = output_schema {
            content.push_str(&format!(
                "\n[output]\nschema = {}\n",
                serde_json::to_string(schema).unwrap()
            ));
        }
        content.push_str(&format!(
            "\n[exec]\nhandler = {}\n",
            serde_json::to_string(handler).unwrap()
        ));
        let path = directory.join(filename);
        std::fs::write(&path, content).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).unwrap();
        }
        path
    }

    #[cfg(unix)]
    /// Return a shell in a private directory accepted by the executable trust policy.
    fn shell_program() -> String {
        use std::os::unix::fs::PermissionsExt;

        static SHELL: OnceLock<(TempDir, String)> = OnceLock::new();
        SHELL
            .get_or_init(|| {
                let directory = TempDir::new().unwrap();
                let executable = directory.path().join("sh");
                std::fs::copy("/bin/sh", &executable).unwrap();
                std::fs::set_permissions(&executable, std::fs::Permissions::from_mode(0o500))
                    .unwrap();
                let executable = std::fs::canonicalize(executable)
                    .unwrap()
                    .to_string_lossy()
                    .into_owned();
                (directory, executable)
            })
            .1
            .clone()
    }

    #[cfg(unix)]
    async fn assert_process_gone(description: &str, pid: i32) {
        tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                match nix::sys::signal::kill(nix::unistd::Pid::from_raw(pid), None) {
                    Err(nix::errno::Errno::ESRCH) => break,
                    Ok(()) | Err(nix::errno::Errno::EPERM) => {
                        tokio::time::sleep(Duration::from_millis(10)).await;
                    }
                    Err(error) => panic!("unexpected error checking {description}: {error}"),
                }
            }
        })
        .await
        .unwrap_or_else(|_| panic!("{description} still exists after cleanup completed"));
    }

    fn inert_handler() -> Vec<String> {
        #[cfg(unix)]
        let program = shell_program();
        #[cfg(not(unix))]
        let program = "/bin/sh".to_owned();
        vec![program, "-c".to_owned(), "exit 0".to_owned()]
    }

    #[tokio::test]
    async fn attacker_controlled_command_names_never_reach_errors() {
        let registry = CommandRegistry::default();
        let oversized = "secret".repeat(MAX_COMMAND_NAME_BYTES);
        let result = invoke_registered_command(
            &registry,
            DeviceCommandInvokeData::new(oversized.clone(), serde_json::Value::Null.into()),
        )
        .await;
        assert_eq!(result.error.as_deref(), Some("invalid command name"));
        assert!(!result.error.unwrap().contains(&oversized));

        let result = invoke_registered_command(
            &registry,
            DeviceCommandInvokeData::new(
                "bounded-unknown".to_owned(),
                serde_json::Value::Null.into(),
            ),
        )
        .await;
        assert_eq!(result.error.as_deref(), Some("command not found"));
    }

    /// One malformed definition does not hide other device commands.
    #[cfg(unix)]
    #[test]
    fn skips_invalid_definitions_and_loads_valid_commands() {
        let directory = TempDir::new().unwrap();
        std::fs::write(directory.path().join("invalid.toml"), b"this is not TOML").unwrap();
        write_command_definition(
            directory.path(),
            "valid.toml",
            "valid",
            &inert_handler(),
            None,
            None,
        );

        let registry = CommandRegistry::load_external(directory.path()).unwrap();

        assert_eq!(registry.manifest().commands.len(), 1);
        assert!(registry.get("valid").is_some());
    }

    #[cfg(unix)]
    #[test]
    fn loads_and_publishes_only_compiled_command_schemas() {
        let directory = TempDir::new().unwrap();
        write_command_definition(
            directory.path(),
            "valid.toml",
            "inspect.disk",
            &inert_handler(),
            Some(
                r##"{"$defs":{"nonnegative":{"type":"integer","minimum":0}},"$ref":"#/$defs/nonnegative","pattern":"(?=ignored ref sibling)"}"##,
            ),
            Some(
                r#"{"type":"object","properties":{"$ref":{"type":"string"},"pattern":{"type":"integer"}},"dependencies":{"pattern":["$ref"]},"const":{"$ref":42,"pattern":"(?=literal)"}}"#,
            ),
        );

        let registry = CommandRegistry::load_external(directory.path()).unwrap();
        assert!(registry.get("inspect.disk").is_some());
        let manifest = registry.manifest();
        assert_eq!(manifest.commands.len(), 1);
        assert_eq!(
            manifest.commands[0].input,
            Some(json!({
                "$defs": {"nonnegative": {"type": "integer", "minimum": 0}},
                "$ref": "#/$defs/nonnegative",
                "pattern": "(?=ignored ref sibling)"
            }))
            .map(Into::into)
        );
        assert_eq!(
            manifest.commands[0].output,
            Some(json!({
                "type": "object",
                "properties": {"$ref": {"type": "string"}, "pattern": {"type": "integer"}},
                "dependencies": {"pattern": ["$ref"]},
                "const": {"$ref": 42, "pattern": "(?=literal)"}
            }))
            .map(Into::into)
        );
    }

    /// Duplicate names deterministically keep the first definition by filename.
    #[cfg(unix)]
    #[test]
    fn skips_duplicate_names_deterministically() {
        let directory = TempDir::new().unwrap();
        write_command_definition_with_description(
            directory.path(),
            "z.toml",
            "duplicate",
            Some("z file"),
            &inert_handler(),
            None,
            None,
        );
        write_command_definition_with_description(
            directory.path(),
            "a.toml",
            "duplicate",
            Some("a file"),
            &inert_handler(),
            None,
            None,
        );

        let registry = CommandRegistry::load_external(directory.path()).unwrap();
        assert_eq!(registry.manifest().commands.len(), 1);
        assert_eq!(
            registry.get("duplicate").unwrap().command.description,
            Some("a file".into())
        );
    }

    /// The manifest and dispatch agree when a built-in replaces a file definition.
    #[cfg(unix)]
    #[tokio::test]
    async fn builtin_replaces_external_command_in_dispatch_and_sorted_manifest() {
        let directory = TempDir::new().unwrap();
        write_command_definition(
            directory.path(),
            "z.toml",
            "zeta",
            &inert_handler(),
            None,
            None,
        );
        write_command_definition(
            directory.path(),
            "a.toml",
            "alpha",
            &inert_handler(),
            None,
            None,
        );

        let mut registry = CommandRegistry::load_external(directory.path()).unwrap();
        assert!(registry.get("alpha").is_some());
        let requested = Arc::new(tokio::sync::Notify::new());
        registry.register_notification(DeviceCommandDescriptor::new("alpha"), requested.clone());
        assert!(registry.get("alpha").is_none());
        let request = DeviceCommandInvokeData::new("alpha", json!(null).into());
        let done = invoke_registered_command(&registry, request).await;
        assert!(matches!(done.status, DeviceCommandStatus::Ok));
        assert!(futures::poll!(Box::pin(requested.notified())).is_ready());

        let names = registry
            .manifest()
            .commands
            .into_iter()
            .map(|command| command.name)
            .collect::<Vec<_>>();
        assert_eq!(names, ["alpha", "zeta"]);
    }

    #[cfg(unix)]
    #[test]
    fn rejects_oversized_aggregate_registry_and_manifest() {
        use std::io::Write as _;

        let registry_directory = TempDir::new().unwrap();
        let definition_count = MAX_COMMAND_REGISTRY_BYTES / MAX_COMMAND_DEFINITION_BYTES + 1;
        for index in 0..definition_count {
            let filename = format!("registry-{index:03}.toml");
            let path = write_command_definition(
                registry_directory.path(),
                &filename,
                &format!("registry-{index:03}"),
                &inert_handler(),
                None,
                None,
            );
            let current_len = std::fs::metadata(&path).unwrap().len() as usize;
            let padding_len = MAX_COMMAND_DEFINITION_BYTES - current_len;
            let mut file = std::fs::OpenOptions::new().append(true).open(path).unwrap();
            file.write_all(b"#").unwrap();
            file.write_all(&vec![b'x'; padding_len - 1]).unwrap();
        }
        let error = CommandRegistry::load_external(registry_directory.path())
            .err()
            .expect("oversized aggregate registry must fail loading");
        assert!(error.to_string().contains("registry exceeds"));

        let manifest_directory = TempDir::new().unwrap();
        let description = "x".repeat(MAX_COMMAND_DEFINITION_BYTES - 4096);
        let command_count = MAX_COMMAND_MANIFEST_BYTES / description.len() + 2;
        for index in 0..command_count {
            write_command_definition_with_description(
                manifest_directory.path(),
                &format!("manifest-{index:03}.toml"),
                &format!("manifest-{index:03}"),
                Some(&description),
                &inert_handler(),
                None,
                None,
            );
        }
        let error = CommandRegistry::load_external(manifest_directory.path())
            .err()
            .expect("oversized manifest must fail loading");
        assert!(error.to_string().contains("manifest exceeds"));
    }

    /// Malformed and unsafe schemas are skipped before entering the registry.
    #[cfg(unix)]
    #[test]
    fn skips_malformed_unbounded_or_external_schemas_at_load_time() {
        let excessive_work = json!({
            "anyOf": (0..=MAX_COMMAND_SCHEMA_WORK)
                .map(|_| json!({}))
                .collect::<Vec<_>>()
        })
        .to_string();
        let expensive_pattern = json!({
            "type": "string",
            "pattern": "a".repeat(MAX_COMMAND_SCHEMA_WORK)
        })
        .to_string();
        for (filename, schema) in [
            ("malformed.toml", r#"{"type":42}"#.to_owned()),
            (
                "external.toml",
                r#"{"$ref":"https://example.invalid/schema"}"#.to_owned(),
            ),
            ("recursive.toml", r##"{"$ref":"#"}"##.to_owned()),
            ("anchor.toml", r##"{"$ref":"#named"}"##.to_owned()),
            (
                "encoded-reference.toml",
                r##"{"$defs":{"self":{"$ref":"#/%24defs/self"}},"$ref":"#/$defs/self"}"##
                    .to_owned(),
            ),
            (
                "mutually-recursive.toml",
                r##"{"$defs":{"a":{"$ref":"#/$defs/b"},"b":{"$ref":"#/$defs/a"}},"$ref":"#/$defs/a"}"##
                    .to_owned(),
            ),
            (
                "backtracking.toml",
                r#"{"type":"string","pattern":"(?=a)"}"#.to_owned(),
            ),
            (
                "referenced-backtracking.toml",
                r##"{"$ref":"#/default","default":{"type":"string","pattern":"(?=a)"}}"##
                    .to_owned(),
            ),
            (
                "referenced-dialect.toml",
                r##"{"$ref":"#/default","default":{"$schema":"http://json-schema.org/draft-04/schema#","type":"null"}}"##
                    .to_owned(),
            ),
            (
                "referenced-malformed.toml",
                r##"{"$ref":"#/default","default":{"type":42}}"##.to_owned(),
            ),
            (
                "single-child-backtracking.toml",
                r#"{"additionalProperties":{"pattern":"(?=a)"}}"#.to_owned(),
            ),
            (
                "tuple-child-backtracking.toml",
                r#"{"items":[{"pattern":"(?=a)"}]}"#.to_owned(),
            ),
            (
                "combinator-child-backtracking.toml",
                r#"{"anyOf":[{"pattern":"(?=a)"}]}"#.to_owned(),
            ),
            (
                "map-child-backtracking.toml",
                r#"{"properties":{"value":{"pattern":"(?=a)"}}}"#.to_owned(),
            ),
            (
                "dependency-child-backtracking.toml",
                r#"{"dependencies":{"value":{"pattern":"(?=a)"}}}"#.to_owned(),
            ),
            (
                "scoped.toml",
                r#"{"$id":"https://example.invalid/schema","type":"null"}"#.to_owned(),
            ),
            (
                "regex-format.toml",
                r#"{"type":"string","format":"regex"}"#.to_owned(),
            ),
            (
                "hidden-scope.toml",
                r#"{"type":"null","default":{"$id":"https://example.invalid/hidden"}}"#
                    .to_owned(),
            ),
            ("excessive-work.toml", excessive_work),
            ("expensive-pattern.toml", expensive_pattern),
            (
                "oversized.toml",
                format!(
                    r#"{{"description":"{}"}}"#,
                    "x".repeat(MAX_COMMAND_SCHEMA_BYTES)
                ),
            ),
        ] {
            let directory = TempDir::new().unwrap();
            write_command_definition(
                directory.path(),
                filename,
                "unsafe-schema",
                &inert_handler(),
                Some(&schema),
                None,
            );
            let registry = CommandRegistry::load_external(directory.path()).unwrap();
            assert!(
                registry.get("unsafe-schema").is_none(),
                "invalid schema from {filename} was loaded"
            );
        }
    }

    /// Schema expansion limits skip only the definition that exceeds them.
    #[cfg(unix)]
    #[test]
    fn skips_schema_reference_expansion_beyond_serialized_byte_limit() {
        let directory = TempDir::new().unwrap();
        let schema = json!({
            "definitions": {
                "large": {
                    "description": "x".repeat(8 * 1024)
                }
            },
            "allOf": (0..70)
                .map(|_| json!({"$ref": "#/definitions/large"}))
                .collect::<Vec<_>>()
        })
        .to_string();
        write_command_definition(
            directory.path(),
            "expanded.toml",
            "expanded",
            &inert_handler(),
            Some(&schema),
            None,
        );

        let registry = CommandRegistry::load_external(directory.path()).unwrap();
        assert!(registry.get("expanded").is_none());
    }

    /// Handler resolution finds PATH entries, accepts trusted path forms and symlinks,
    /// and skips writable targets.
    #[cfg(unix)]
    #[test]
    fn resolves_relative_and_symlinked_executables_and_skips_unsafe_programs() {
        use std::os::unix::fs::PermissionsExt;
        use std::os::unix::fs::symlink;

        let relative = TempDir::new().unwrap();
        let resolved = resolve_handler_program(Path::new("sh"), relative.path()).unwrap();
        assert!(resolved.is_absolute());

        let local = TempDir::new().unwrap();
        let executable = local.path().join("handler.bin");
        std::fs::write(&executable, b"#!/bin/sh\nexit 0\n").unwrap();
        std::fs::set_permissions(&executable, std::fs::Permissions::from_mode(0o500)).unwrap();
        write_command_definition(
            local.path(),
            "local.toml",
            "local",
            &["./handler.bin".to_owned()],
            None,
            None,
        );
        let registry = CommandRegistry::load_external(local.path()).unwrap();
        assert_eq!(
            registry.get_loaded("local").unwrap().executable,
            std::fs::canonicalize(executable).unwrap()
        );

        let writable = TempDir::new().unwrap();
        let executable = writable.path().join("handler.bin");
        std::fs::write(&executable, b"#!/bin/sh\nexit 0\n").unwrap();
        std::fs::set_permissions(&executable, std::fs::Permissions::from_mode(0o770)).unwrap();
        write_command_definition(
            writable.path(),
            "writable.toml",
            "writable",
            &[executable.to_string_lossy().into_owned()],
            None,
            None,
        );
        let registry = CommandRegistry::load_external(writable.path()).unwrap();
        assert!(registry.get("writable").is_none());

        let linked = TempDir::new().unwrap();
        let executable = linked.path().join("handler.bin");
        symlink(shell_program(), &executable).unwrap();
        write_command_definition(
            linked.path(),
            "linked.toml",
            "linked",
            &[executable.to_string_lossy().into_owned()],
            None,
            None,
        );
        let registry = CommandRegistry::load_external(linked.path()).unwrap();
        assert!(registry.get("linked").is_some());
        assert_eq!(
            registry.get_loaded("linked").unwrap().executable,
            PathBuf::from(shell_program())
        );
    }

    #[cfg(not(unix))]
    #[test]
    fn external_commands_fail_closed_without_descriptor_security() {
        let directory = TempDir::new().unwrap();
        write_command_definition(
            directory.path(),
            "command.toml",
            "command",
            &inert_handler(),
            None,
            None,
        );
        let error = CommandRegistry::load_external(directory.path())
            .err()
            .expect("unsupported secure loading must fail closed");
        assert!(error.to_string().contains("unsupported on this platform"));
    }

    /// Definition symlinks load trusted targets and skip replaceable or non-file targets.
    #[cfg(unix)]
    #[test]
    fn follows_trusted_definition_symlinks_and_rejects_unsafe_targets() {
        use std::os::unix::fs::PermissionsExt;
        use std::os::unix::fs::symlink;

        let directory = TempDir::new().unwrap();
        let target = write_command_definition(
            directory.path(),
            "target.txt",
            "target",
            &inert_handler(),
            None,
            None,
        );
        symlink(&target, directory.path().join("linked.toml")).unwrap();
        let registry = CommandRegistry::load_external(directory.path()).unwrap();
        assert!(registry.get("target").is_some());

        std::fs::remove_file(directory.path().join("linked.toml")).unwrap();
        std::fs::create_dir(directory.path().join("directory.toml")).unwrap();
        let registry = CommandRegistry::load_external(directory.path()).unwrap();
        assert!(registry.manifest().commands.is_empty());

        std::fs::remove_dir(directory.path().join("directory.toml")).unwrap();
        let insecure = write_command_definition(
            directory.path(),
            "insecure.toml",
            "insecure",
            &inert_handler(),
            None,
            None,
        );
        std::fs::set_permissions(&insecure, std::fs::Permissions::from_mode(0o660)).unwrap();
        let registry = CommandRegistry::load_external(directory.path()).unwrap();
        assert!(registry.get("insecure").is_none());

        let unsafe_target = directory.path().join("unsafe-target.txt");
        std::fs::rename(&insecure, &unsafe_target).unwrap();
        let linked = directory.path().join("linked-insecure.toml");
        symlink(&unsafe_target, &linked).unwrap();
        let registry = CommandRegistry::load_external(directory.path()).unwrap();
        assert!(registry.get("insecure").is_none());
    }

    #[cfg(unix)]
    #[test]
    fn follows_a_trusted_commands_directory_symlink() {
        use std::os::unix::fs::symlink;

        let root = TempDir::new().unwrap();
        let target = root.path().join("commands-target");
        std::fs::create_dir(&target).unwrap();
        write_command_definition(
            &target,
            "linked.toml",
            "linked-directory",
            &inert_handler(),
            None,
            None,
        );
        let linked = root.path().join("commands");
        symlink(&target, &linked).unwrap();

        let registry = CommandRegistry::load_external(&linked).unwrap();
        assert!(registry.get("linked-directory").is_some());

        std::fs::remove_file(&linked).unwrap();
        symlink(root.path().join("missing"), &linked).unwrap();
        let error = CommandRegistry::load_external(&linked)
            .err()
            .expect("dangling commands directory symlink must fail loading");
        assert!(error.to_string().contains("directory symlink"));
    }

    #[cfg(unix)]
    #[test]
    fn rejects_insecure_parent_and_untrusted_owner() {
        use std::os::unix::fs::PermissionsExt;

        let directory = TempDir::new().unwrap();
        let insecure_parent = directory.path().join("insecure-parent");
        let commands = insecure_parent.join("commands");
        std::fs::create_dir(&insecure_parent).unwrap();
        std::fs::create_dir(&commands).unwrap();
        std::fs::set_permissions(&insecure_parent, std::fs::Permissions::from_mode(0o770)).unwrap();
        write_command_definition(
            &commands,
            "command.toml",
            "command",
            &inert_handler(),
            None,
            None,
        );
        let error = CommandRegistry::load_external(&commands)
            .err()
            .expect("writable parent must fail loading");
        assert!(format!("{error:#}").contains("group- or world-writable"));

        let effective = nix::unistd::geteuid().as_raw();
        let untrusted = (1..u32::MAX)
            .find(|owner| *owner != effective)
            .expect("there is an untrusted uid");
        let error = validate_trusted_owner(untrusted, "fixture").unwrap_err();
        assert!(error.to_string().contains("expected root or effective uid"));
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn spawn_failures_do_not_expose_handler_arguments() {
        use std::os::unix::fs::PermissionsExt;

        let directory = TempDir::new().unwrap();
        let executable = directory.path().join("removed-handler");
        std::fs::write(&executable, b"#!/bin/sh\nexit 0\n").unwrap();
        std::fs::set_permissions(&executable, std::fs::Permissions::from_mode(0o700)).unwrap();
        let secret_argument = "secret-handler-argument-sentinel";
        write_command_definition(
            directory.path(),
            "spawn.toml",
            "spawn",
            &[
                executable.to_string_lossy().into_owned(),
                secret_argument.to_owned(),
            ],
            None,
            None,
        );
        let registry = CommandRegistry::load_external(directory.path()).unwrap();
        std::fs::remove_file(&executable).unwrap();
        let request =
            DeviceCommandInvokeData::new("spawn".to_owned(), serde_json::Value::Null.into());

        let local_error = match execute_external_command(
            registry.get_loaded("spawn").unwrap(),
            &request,
            None,
            &CancellationToken::new(),
        )
        .await
        {
            Ok(_) => panic!("removed executable unexpectedly spawned"),
            Err(error) => error,
        };
        let local_message = format!("{local_error:#}");
        assert!(local_message.contains(&executable.to_string_lossy().into_owned()));
        assert!(!local_message.contains(secret_argument));

        let result = invoke_registered_command(&registry, request).await;
        assert!(matches!(result.status, DeviceCommandStatus::Error));
        assert_eq!(result.error.as_deref(), Some("failed to execute command"));
        assert!(!result.error.unwrap().contains(secret_argument));
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn cancelling_a_handler_future_terminates_its_subprocess() {
        let directory = TempDir::new().unwrap();
        let pid_path = directory.path().join("handler.pid");
        write_command_definition(
            directory.path(),
            "long-running.toml",
            "long-running",
            &[
                shell_program(),
                "-c".to_owned(),
                format!(
                    "sleep 60 & descendant=$!; echo \"$$ $descendant\" > '{}'; wait",
                    pid_path.display()
                ),
            ],
            None,
            None,
        );
        let registry = Arc::new(CommandRegistry::load_external(directory.path()).unwrap());
        let task_registry = registry.clone();
        let cancellation = CancellationToken::new();
        let task_cancellation = cancellation.clone();
        let task = tokio::spawn(async move {
            invoke_registered_command_with_cancellation(
                &task_registry,
                DeviceCommandInvokeData::new(
                    "long-running".to_owned(),
                    serde_json::Value::Null.into(),
                ),
                &task_cancellation,
            )
            .await
        });

        let (parent_pid, descendant_pid) = tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                if let Ok(raw) = tokio::fs::read_to_string(&pid_path).await {
                    let mut fields = raw.split_whitespace().map(str::parse::<i32>);
                    if let (Some(Ok(parent)), Some(Ok(descendant)), None) =
                        (fields.next(), fields.next(), fields.next())
                    {
                        break (parent, descendant);
                    }
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("handler subprocess did not start");

        cancellation.cancel();
        let result = tokio::time::timeout(Duration::from_secs(5), task)
            .await
            .expect("handler cancellation did not finish")
            .expect("handler task panicked");
        assert!(matches!(result.status, DeviceCommandStatus::Error));
        for (description, pid) in [
            ("handler parent", parent_pid),
            ("handler descendant", descendant_pid),
        ] {
            assert_process_gone(description, pid).await;
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn successful_handler_cleans_up_background_descendants() {
        let directory = TempDir::new().unwrap();
        let pid_path = directory.path().join("background.pid");
        write_command_definition(
            directory.path(),
            "background.toml",
            "background",
            &[
                shell_program(),
                "-c".to_owned(),
                format!(
                    "sleep 60 </dev/null >/dev/null 2>&1 & echo $! > '{}'; exit 0",
                    pid_path.display()
                ),
            ],
            None,
            None,
        );
        let registry = CommandRegistry::load_external(directory.path()).unwrap();

        let result = invoke_registered_command(
            &registry,
            DeviceCommandInvokeData::new("background".to_owned(), serde_json::Value::Null.into()),
        )
        .await;

        assert!(matches!(result.status, DeviceCommandStatus::Ok));
        let descendant_pid = std::fs::read_to_string(pid_path)
            .unwrap()
            .trim()
            .parse::<i32>()
            .unwrap();
        assert_process_gone("handler background descendant", descendant_pid).await;
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn invalid_input_is_rejected_before_the_handler_starts() {
        let directory = TempDir::new().unwrap();
        let marker = directory.path().join("started");
        let handler = vec![
            shell_program(),
            "-c".to_owned(),
            format!("touch -- {}", marker.display()),
        ];
        write_command_definition(
            directory.path(),
            "validated.toml",
            "validated",
            &handler,
            Some(r#"{"type":"integer"}"#),
            None,
        );
        let registry = CommandRegistry::load_external(directory.path()).unwrap();

        let result = invoke_registered_command(
            &registry,
            DeviceCommandInvokeData::new("validated".to_owned(), (json!("not an integer")).into()),
        )
        .await;

        assert!(matches!(result.status, DeviceCommandStatus::Error));
        assert!(
            result
                .error
                .as_deref()
                .is_some_and(|error| error.contains("declared schema"))
        );
        assert!(!marker.exists(), "invalid input started the command");
        assert!(
            !result
                .error
                .as_deref()
                .is_some_and(|error| error.contains("not an integer")),
            "schema errors must not echo rejected input"
        );

        let oversized_scalar = "secret-value".repeat(1024 * 1024 / "secret-value".len());
        let result = invoke_registered_command(
            &registry,
            DeviceCommandInvokeData::new("validated".to_owned(), (json!(oversized_scalar)).into()),
        )
        .await;
        assert!(matches!(result.status, DeviceCommandStatus::Error));
        assert!(
            result
                .error
                .as_deref()
                .is_some_and(|error| error.contains("scalar-byte limit"))
        );
        assert!(!result.error.unwrap().contains("secret-value"));
        assert!(!marker.exists(), "over-budget input started the command");

        let oversized_value = serde_json::Value::Array(
            (0..MAX_COMMAND_INSTANCE_NODES)
                .map(|_| serde_json::Value::Null)
                .collect(),
        );
        let result = invoke_registered_command(
            &registry,
            DeviceCommandInvokeData::new("validated".to_owned(), oversized_value.into()),
        )
        .await;
        assert!(matches!(result.status, DeviceCommandStatus::Error));
        assert!(
            result
                .error
                .as_deref()
                .is_some_and(|error| error.contains("maximum node count"))
        );
        assert!(!marker.exists(), "over-budget input started the command");
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn invalid_output_is_discarded_and_reported_as_failure() {
        let directory = TempDir::new().unwrap();
        let handler = vec![
            shell_program(),
            "-c".to_owned(),
            r#"printf '%s\n' '{"type":"Output","data":"wrong"}'"#.to_owned(),
        ];
        write_command_definition(
            directory.path(),
            "validated.toml",
            "validated",
            &handler,
            None,
            Some(r#"{"type":"integer"}"#),
        );
        let registry = CommandRegistry::load_external(directory.path()).unwrap();

        let result = invoke_registered_command(
            &registry,
            DeviceCommandInvokeData::new("validated".to_owned(), serde_json::Value::Null.into()),
        )
        .await;

        assert!(matches!(result.status, DeviceCommandStatus::Error));
        assert!(result.output.is_none());
        assert!(
            result
                .error
                .as_deref()
                .is_some_and(|error| error.contains("output does not satisfy"))
        );
    }

    /// Unknown or incomplete frames must not erase a valid, schema-checked output.
    #[cfg(unix)]
    #[tokio::test]
    async fn valid_input_and_output_satisfy_the_compiled_policy() {
        let directory = TempDir::new().unwrap();
        let handler = vec![
            shell_program(),
            "-c".to_owned(),
            r#"printf '%s\n' '{"type":"Future"}' '{"type":"Output","data":7}' '{"type":"Output"}' '{"type":"Item"}'"#.to_owned(),
        ];
        write_command_definition(
            directory.path(),
            "validated.toml",
            "validated",
            &handler,
            Some(r#"{"type":"integer"}"#),
            Some(r#"{"type":"integer"}"#),
        );
        let registry = CommandRegistry::load_external(directory.path()).unwrap();

        let result = invoke_registered_command(
            &registry,
            DeviceCommandInvokeData::new("validated".to_owned(), (json!(3)).into()),
        )
        .await;

        assert!(matches!(result.status, DeviceCommandStatus::Ok));
        assert_eq!(result.output, Some(json!(7).into()));
    }

    #[test]
    fn every_command_runtime_has_an_absolute_ceiling() {
        assert_eq!(
            bounded_command_timeout(None, None),
            std::time::Duration::from_secs(DEFAULT_COMMAND_TIMEOUT)
        );
        assert_eq!(
            bounded_command_timeout(None, Some(12)),
            std::time::Duration::from_secs(12)
        );
        assert_eq!(
            bounded_command_timeout(Some(u64::MAX), None),
            MAX_COMMAND_RUNTIME
        );
    }
}
