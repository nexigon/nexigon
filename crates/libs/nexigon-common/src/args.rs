//! Command-line syntax shared by Nexigon CLI and Nexigon Agent.

use std::path::PathBuf;
use std::str::FromStr;

use anyhow::anyhow;
use anyhow::bail;
use clap::Subcommand;
use nexigon_api::types::repositories::AddTagItem;
use nexigon_api::types::repositories::RepositoryAssetId;
use nexigon_api::types::repositories::RepositoryVisibility;
use nexigon_ids::ids::OrganizationId;

fn parse_json_object(s: &str) -> Result<serde_json::Value, String> {
    let value: serde_json::Value =
        serde_json::from_str(s).map_err(|e| format!("invalid JSON: {e}"))?;
    if !value.is_object() {
        return Err("metadata must be a JSON object".to_owned());
    }
    Ok(value)
}

/// Argument describing a tag to add.
#[derive(Debug, Clone)]
pub struct AddTagArg(pub AddTagItem);

impl FromStr for AddTagArg {
    type Err = anyhow::Error;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        let mut parts = s.split(',');
        let tag = parts
            .next()
            .ok_or_else(|| anyhow!("missing tag"))?
            .to_string();
        let mut locked = false;
        let mut reassign = false;
        for part in parts {
            match part {
                "locked" => locked = true,
                "reassign" => reassign = true,
                _ => bail!("unknown tag option: {part}"),
            }
        }
        Ok(Self(
            AddTagItem::new(tag)
                .with_locked(Some(locked))
                .with_reassign(Some(reassign)),
        ))
    }
}

/// Repository subcommand.
#[derive(Debug, Subcommand)]
pub enum RepositoriesCmd {
    /// Resolve a repository by name.
    Resolve {
        /// Repository name or ID.
        repository: String,
    },
    /// Get repository details.
    Info {
        /// Repository name or ID.
        repository: String,
    },
    /// Create a new repository.
    Create {
        /// Organization ID. Inferred by the Nexigon CLI with an organization token.
        #[clap(long)]
        organization: Option<OrganizationId>,
        /// Display name.
        display_name: String,
        /// Path name, unique within the organization. Defaults to `default`,
        /// with a numeric suffix if it is already taken.
        #[clap(long)]
        path_name: Option<String>,
        /// Repository visibility.
        #[clap(long, value_parser = parse_repository_visibility)]
        visibility: Option<RepositoryVisibility>,
    },
    /// Delete a repository.
    Delete {
        /// Repository name or ID.
        repository: String,
    },
    /// Rename a repository.
    Rename {
        /// Repository name or ID.
        repository: String,
        /// New display name.
        display_name: String,
    },
    /// Set repository visibility.
    SetVisibility {
        /// Repository name or ID.
        repository: String,
        /// New visibility.
        #[clap(value_parser = parse_repository_visibility)]
        visibility: RepositoryVisibility,
    },
    /// Set repository path name.
    SetPathName {
        /// Repository name or ID.
        repository: String,
        /// New path name.
        path_name: String,
    },
    /// Set repository slug.
    SetSlug {
        /// Repository name or ID.
        repository: String,
        /// New slug.
        slug: String,
    },
    /// Request a pre-signed URL for downloading an asset.
    IssueUrl {
        /// Asset ID or path (repository/package/tag/filename).
        asset: String,
        /// Optional filename for the download URL.
        #[clap(long)]
        filename: Option<String>,
    },
    /// Manage linked projects.
    #[clap(subcommand)]
    Projects(RepositoryProjectsCmd),
    /// Manage S3 configuration.
    #[clap(subcommand)]
    S3(RepositoryS3Cmd),
    /// Manage repository assets.
    #[clap(subcommand)]
    Assets(AssetsCmd),
    /// Manage packages.
    #[clap(subcommand)]
    Packages(PackagesCmd),
    /// Manage package versions.
    #[clap(subcommand)]
    Versions(VersionsCmd),
}

/// Repository projects subcommand.
#[derive(Debug, Subcommand)]
pub enum RepositoryProjectsCmd {
    /// List projects linked to a repository.
    List {
        /// Repository name or ID.
        repository: String,
    },
}

/// Repository S3 subcommand.
#[derive(Debug, Subcommand)]
pub enum RepositoryS3Cmd {
    /// Get S3 configuration.
    Get {
        /// Repository name or ID.
        repository: String,
    },
    /// Set S3 configuration from a JSON object.
    Set {
        /// Repository name or ID.
        repository: String,
        /// S3 config JSON.
        config: String,
    },
}

/// Packages subcommand.
#[derive(Debug, Subcommand)]
pub enum PackagesCmd {
    /// Replace version retention limits. Existing versions are affected immediately.
    SetRetention {
        /// Package path or ID.
        package: String,
        /// Maximum number of newest unsealed versions to keep.
        #[clap(long, value_parser = clap::value_parser!(u32).range(1..=2147483647), required_unless_present_any = ["max_age_days", "disable"], conflicts_with = "disable")]
        max_versions: Option<u32>,
        /// Maximum age of unsealed versions in fixed 24-hour days.
        #[clap(long, value_parser = clap::value_parser!(u32).range(1..=2147483647), conflicts_with = "disable")]
        max_age_days: Option<u32>,
        /// Disable package retention. Explicit version schedules still apply.
        #[clap(long)]
        disable: bool,
    },

    /// List packages in a repository.
    List {
        /// Repository name or ID.
        repository: String,
    },
    /// Get package details.
    Info {
        /// Package path or ID.
        package: String,
    },
    /// Create a new package.
    Create {
        /// Repository name or ID.
        repository: String,
        /// Package name.
        name: String,
        /// Optional package kind.
        #[clap(long)]
        kind: Option<String>,
        /// Optional JSON metadata.
        #[clap(long, value_parser = parse_json_object)]
        metadata: Option<serde_json::Value>,
    },
    /// Delete a package.
    Delete {
        /// Package path or ID.
        package: String,
    },
    /// Rename a package.
    Rename {
        /// Package path or ID.
        package: String,
        /// New package name.
        name: String,
    },
    /// Set package kind.
    SetKind {
        /// Package path or ID.
        package: String,
        /// New package kind. Omit to clear.
        kind: Option<String>,
    },
    /// Set package metadata from a JSON object.
    SetMetadata {
        /// Package path or ID.
        package: String,
        /// Metadata JSON object.
        #[clap(value_parser = parse_json_object)]
        metadata: serde_json::Value,
    },
    /// Manage package assets.
    #[clap(subcommand)]
    Assets(PackageAssetsCmd),
    /// Manage package versions.
    #[clap(subcommand)]
    Versions(PackageVersionsCmd),
    /// Query package tags.
    #[clap(subcommand)]
    Tags(PackageTagsCmd),
}

/// Package assets subcommand.
#[derive(Debug, Subcommand)]
pub enum PackageAssetsCmd {
    /// Add an asset to a package.
    Add {
        /// Package path or ID.
        package: String,
        /// Asset ID.
        asset_id: RepositoryAssetId,
        /// Asset filename.
        filename: String,
        /// Optional JSON metadata.
        #[clap(long, value_parser = parse_json_object)]
        metadata: Option<serde_json::Value>,
    },
    /// Remove an asset from a package.
    Remove {
        /// Package path or ID.
        package: String,
        /// Asset filename.
        filename: String,
    },
    /// Set package asset metadata from a JSON object.
    SetMetadata {
        /// Package path or ID.
        package: String,
        /// Asset filename.
        filename: String,
        /// Metadata JSON object.
        #[clap(value_parser = parse_json_object)]
        metadata: serde_json::Value,
    },
}

/// Package versions nested under packages.
#[derive(Debug, Subcommand)]
pub enum PackageVersionsCmd {
    /// List a page of package versions, newest first.
    List {
        /// Package path or ID.
        package: String,
        /// Only list versions whose name, ID, or one of whose tags contains this
        /// text, ignoring case.
        #[clap(long)]
        search: Option<String>,
        /// Maximum number of versions to return.
        #[clap(long)]
        limit: Option<u32>,
        /// Cursor from a previous page's `nextCursor`.
        #[clap(long)]
        cursor: Option<String>,
    },
}

/// Package tags nested under packages.
#[derive(Debug, Subcommand)]
pub enum PackageTagsCmd {
    /// List a page of package tags and their versions, most recently assigned first.
    List {
        /// Package path or ID.
        package: String,
        /// Only list tags containing this text, ignoring case.
        #[clap(long)]
        search: Option<String>,
        /// Maximum number of tags to return.
        #[clap(long)]
        limit: Option<u32>,
        /// Cursor from a previous page's `nextCursor`.
        #[clap(long)]
        cursor: Option<String>,
    },
}

/// Package versions subcommand.
#[derive(Debug, Subcommand)]
pub enum VersionsCmd {
    /// Permanently protect a version from content changes and deletion; cancel its
    /// deadline.
    Seal {
        /// Version path or ID.
        version: String,
    },
    /// Mark a version as a release, which protects it from deletion and package
    /// retention; cancel its deadline.
    MarkRelease {
        /// Version path or ID.
        version: String,
    },
    /// Remove the release mark of a version, which makes it subject to package
    /// retention again.
    UnmarkRelease {
        /// Version path or ID.
        version: String,
    },

    /// Resolve a package version by path (repository/package/tag).
    Resolve {
        /// Version path (repository/package/tag) to resolve.
        version: String,
    },
    /// Get detailed information about a package version.
    Info {
        /// Version ID or path (repository/package/tag).
        version: String,
    },
    /// Create a new package version.
    Create {
        /// Package path or ID.
        package: String,
        /// Optional version name.
        #[clap(long)]
        name: Option<String>,
        /// Earliest deletion time (RFC 3339 with timezone), e.g. 2027-01-31T00:00:00Z.
        #[clap(long, conflicts_with = "delete_after")]
        delete_at: Option<jiff::Timestamp>,
        /// Delete after a positive duration from now, e.g. 7d or 2h30m (days are 24h).
        #[clap(long, value_name = "DURATION", value_parser = parse_deletion_duration)]
        delete_after: Option<jiff::SignedDuration>,
        /// Tags to add.
        #[clap(long = "tag")]
        tags: Vec<AddTagArg>,
        /// Optional JSON metadata.
        #[clap(long, value_parser = parse_json_object)]
        metadata: Option<serde_json::Value>,
        /// Base version path or ID, which devices must have run before this version.
        #[clap(long)]
        base: Option<String>,
    },
    /// Set or clear the base version, which devices must have run before a version.
    SetBase {
        /// Package version path or ID.
        version: String,
        /// Base version path or ID.
        #[clap(required_unless_present = "clear", conflicts_with = "clear")]
        base: Option<String>,
        /// Clear the base version.
        #[clap(long)]
        clear: bool,
    },
    /// Delete a package version.
    Delete {
        /// Package version path or ID.
        version: String,
    },
    /// Schedule deletion of a version and all its tags, or cancel its deadline.
    ScheduleDeletion {
        /// Package version path or ID.
        version: String,
        /// Future deletion time (RFC 3339 with timezone).
        #[clap(
            long,
            required_unless_present_any = ["cancel", "delete_after"],
            conflicts_with_all = ["cancel", "delete_after"]
        )]
        at: Option<jiff::Timestamp>,
        /// Delete after a positive duration from now, e.g. 7d or 2h30m (days are 24h).
        #[clap(long, value_name = "DURATION", value_parser = parse_deletion_duration, conflicts_with = "cancel")]
        delete_after: Option<jiff::SignedDuration>,
        /// Cancel the deadline. Package retention still applies.
        #[clap(long)]
        cancel: bool,
    },
    /// Rename a package version.
    Rename {
        /// Package version path or ID.
        version: String,
        /// New version name. Omit to clear.
        name: Option<String>,
    },
    /// Set package version metadata from a JSON object.
    SetMetadata {
        /// Package version path or ID.
        version: String,
        /// Metadata JSON object.
        #[clap(value_parser = parse_json_object)]
        metadata: serde_json::Value,
    },
    /// Add tags to a version.
    Tag {
        /// Package version path or ID.
        version: String,
        /// Tags to add.
        #[clap(long = "tag")]
        tags: Vec<AddTagArg>,
    },
    /// Remove tags from a version.
    Untag {
        /// Package version path or ID.
        version: String,
        /// Tags to remove.
        #[clap(long = "tag")]
        tags: Vec<String>,
    },
    /// Manage the assets of a package version.
    #[clap(subcommand)]
    Assets(VersionAssetsCmd),
}

/// Version assets subcommand.
#[derive(Debug, Subcommand)]
pub enum VersionAssetsCmd {
    /// Add an asset to a package version.
    Add {
        /// Package version path or ID.
        version: String,
        /// Asset ID.
        asset_id: RepositoryAssetId,
        /// Asset filename.
        filename: String,
        /// Optional JSON metadata.
        #[clap(long, value_parser = parse_json_object)]
        metadata: Option<serde_json::Value>,
    },
    /// Remove an asset from a package version.
    Remove {
        /// Package version path or ID.
        version: String,
        /// Asset filename.
        filename: String,
    },
    /// Set version asset metadata from a JSON object.
    SetMetadata {
        /// Package version path or ID.
        version: String,
        /// Asset filename.
        filename: String,
        /// Metadata JSON object.
        #[clap(value_parser = parse_json_object)]
        metadata: serde_json::Value,
    },
}

/// Assets subcommand.
#[derive(Debug, Subcommand)]
pub enum AssetsCmd {
    /// List assets in a repository.
    List {
        /// Repository name or ID.
        repository: String,
    },
    /// Get asset details.
    Info {
        /// Asset ID or path (repository/package/tag/filename).
        asset: String,
    },
    /// Upload an asset to the repository.
    Upload {
        /// Repository name or ID.
        repository: String,
        /// Path to the asset.
        path: PathBuf,
    },
    /// Delete an asset.
    Delete {
        /// Asset ID or path (repository/package/tag/filename).
        asset: String,
    },
    /// Request a pre-signed URL for uploading an asset.
    IssueUploadUrl {
        /// Asset ID or path (repository/package/tag/filename).
        asset: String,
    },
}

/// Parse a positive retention duration with fixed-length days and weeks.
fn parse_deletion_duration(value: &str) -> Result<jiff::SignedDuration, String> {
    let span: jiff::Span = value
        .parse()
        .map_err(|error| format!("invalid duration (use e.g. 7d or 2h30m): {error}"))?;
    let duration = span
        .to_duration(jiff::SpanRelativeTo::days_are_24_hours())
        .map_err(|error| format!("duration must use fixed units, not months or years: {error}"))?;
    if !duration.is_positive() {
        return Err("duration must be greater than zero".to_owned());
    }
    Ok(duration)
}

fn parse_repository_visibility(visibility: &str) -> Result<RepositoryVisibility, String> {
    match visibility {
        "public" => Ok(RepositoryVisibility::Public),
        "private" => Ok(RepositoryVisibility::Private),
        _ => Err("expected one of public, private".to_owned()),
    }
}
