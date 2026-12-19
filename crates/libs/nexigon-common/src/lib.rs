//! Repository commands shared by Nexigon CLI and Nexigon Agent.
//!
//! [`execute_repositories_cmd`] and [`execute_versions_cmd`] use
//! [`nexigon_rpc::Execute`] to invoke typed actions. The path parsers
//! work locally. The resolvers query Nexigon Hub for names and paths
//! and accept complete IDs directly.
//!
//! See [`secure_file`] for private configuration and credential files.

use std::io::Write;

use anyhow::Context;
use nexigon_api::Action;
use nexigon_api::types::pagination::PageRequest;
use nexigon_rpc::Execute;
use sidex::types::JsonValue;
use sidex::types::Map;
use sidex::types::Str;

mod args;
mod packages;
mod paths;
mod repositories;
mod repository_upload;
mod resolve;
pub mod secure_file;
mod versions;

pub use args::AddTagArg;
pub use args::AssetsCmd;
pub use args::PackageAssetsCmd;
pub use args::PackageTagsCmd;
pub use args::PackageVersionsCmd;
pub use args::PackagesCmd;
pub use args::RepositoriesCmd;
pub use args::RepositoryProjectsCmd;
pub use args::RepositoryS3Cmd;
pub use args::VersionAssetsCmd;
pub use args::VersionsCmd;
pub use paths::AssetPath;
pub use paths::PackagePath;
pub use paths::ParsePathError;
pub use paths::VersionPath;
pub use paths::parse_asset_path;
pub use paths::parse_package_path;
pub use paths::parse_version_path;
pub use repositories::execute_repositories_cmd;
pub use resolve::get_version_details;
pub use resolve::resolve_asset;
pub use resolve::resolve_package;
pub use resolve::resolve_repository;
pub use resolve::resolve_version;
pub use versions::execute_versions_cmd;

fn metadata_map(value: &serde_json::Value) -> anyhow::Result<Map<Str, JsonValue>> {
    let object = value
        .as_object()
        .context("metadata must be a JSON object")?;
    Ok(object
        .iter()
        .map(|(key, value)| (key.as_str().into(), value.clone().into()))
        .collect())
}

/// Run an action and print its successful response as pretty JSON.
///
/// A transport error includes the operation being attempted. A rejected
/// action retains the error returned by Nexigon Hub.
pub async fn execute_and_print_json(
    executor: &mut impl Execute,
    action: impl Action,
    operation: &'static str,
) -> anyhow::Result<()> {
    let output = executor.execute(action).await.context(operation)??;
    write_json(&output)
}

/// Write a pretty-printed JSON command result to standard output.
pub fn write_json(output: &impl serde::Serialize) -> anyhow::Result<()> {
    let mut stdout = std::io::stdout().lock();
    serde_json::to_writer_pretty(&mut stdout, output).context("writing JSON output")?;
    stdout.flush().context("flushing JSON output")
}

/// Request a page with an optional size, continuing from a previous page's cursor.
pub fn page_request(limit: Option<u32>, cursor: Option<&str>) -> PageRequest {
    PageRequest::new()
        .with_limit(limit)
        .with_cursor(cursor.map(Into::into))
}
