//! Parse and format repository paths without contacting Nexigon Hub.

use std::str::FromStr;

/// A structural error in a package, version or asset path.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[non_exhaustive]
pub enum ParsePathError {
    /// The path ended before a required component.
    #[error("missing {0}")]
    Missing(&'static str),
    /// A required component was present but empty.
    #[error("{0} must not be empty")]
    Empty(&'static str),
    /// A package or version path continued after its last component.
    #[error("too many parts in {0} path")]
    Extra(&'static str),
    /// The filename starts or ends with a slash or contains consecutive slashes.
    #[error("filename components must not be empty")]
    EmptyFilenameComponent,
}

/// A file in a package version, written as `repository/package/tag/filename`.
/// The filename may contain slashes.
///
/// ```
/// use nexigon_common::{AssetPath, ParsePathError};
///
/// let path: AssetPath = "images/os/stable/arm64/root.img".parse()?;
/// assert_eq!(path.tag, "stable");
/// assert_eq!(path.filename, "arm64/root.img");
/// assert_eq!(path.to_string(), "images/os/stable/arm64/root.img");
/// # Ok::<(), ParsePathError>(())
/// ```
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AssetPath {
    /// Repository name.
    pub repository: String,
    /// Package name within the repository.
    pub package: String,
    /// Tag selecting the package version.
    pub tag: String,
    /// Relative filename, including any nested directories.
    pub filename: String,
}

/// Compatibility wrapper for `str::parse::<AssetPath>()` that returns an `anyhow` error.
pub fn parse_asset_path(path: &str) -> anyhow::Result<AssetPath> {
    Ok(path.parse()?)
}

impl FromStr for AssetPath {
    type Err = ParsePathError;

    fn from_str(path: &str) -> Result<Self, Self::Err> {
        let mut parts = path.splitn(4, '/');
        let VersionPath {
            repository,
            package,
            tag,
        } = VersionPath::parse_prefix(&mut parts)?;
        let filename = parts.next().ok_or(ParsePathError::Missing("filename"))?;
        if filename.split('/').any(str::is_empty) {
            return Err(ParsePathError::EmptyFilenameComponent);
        }
        Ok(AssetPath {
            repository,
            package,
            tag,
            filename: filename.to_owned(),
        })
    }
}

impl std::fmt::Display for AssetPath {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "{}/{}/{}/{}",
            self.repository, self.package, self.tag, self.filename
        )
    }
}

/// A package version, written as `repository/package/tag`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VersionPath {
    /// Repository name.
    pub repository: String,
    /// Package name within the repository.
    pub package: String,
    /// Tag selecting the package version.
    pub tag: String,
}

/// Compatibility wrapper for `str::parse::<VersionPath>()` that returns an `anyhow`
/// error.
pub fn parse_version_path(path: &str) -> anyhow::Result<VersionPath> {
    Ok(path.parse()?)
}

impl VersionPath {
    fn parse_prefix<'a>(parts: &mut impl Iterator<Item = &'a str>) -> Result<Self, ParsePathError> {
        let PackagePath {
            repository,
            package,
        } = PackagePath::parse_prefix(parts)?;
        let tag = next_path_component(parts, "version tag")?.to_owned();
        Ok(Self {
            repository,
            package,
            tag,
        })
    }
}

impl FromStr for VersionPath {
    type Err = ParsePathError;

    fn from_str(path: &str) -> Result<Self, Self::Err> {
        let mut parts = path.split('/');
        let parsed = Self::parse_prefix(&mut parts)?;
        if parts.next().is_some() {
            return Err(ParsePathError::Extra("version"));
        }
        Ok(parsed)
    }
}

impl std::fmt::Display for VersionPath {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}/{}/{}", self.repository, self.package, self.tag)
    }
}

/// A named package, written as `repository/package`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PackagePath {
    /// Repository name.
    pub repository: String,
    /// Package name within the repository.
    pub package: String,
}

/// Compatibility wrapper for `str::parse::<PackagePath>()` that returns an `anyhow`
/// error.
pub fn parse_package_path(path: &str) -> anyhow::Result<PackagePath> {
    Ok(path.parse()?)
}

impl PackagePath {
    fn parse_prefix<'a>(parts: &mut impl Iterator<Item = &'a str>) -> Result<Self, ParsePathError> {
        Ok(Self {
            repository: next_path_component(parts, "repository")?.to_owned(),
            package: next_path_component(parts, "package")?.to_owned(),
        })
    }
}

impl FromStr for PackagePath {
    type Err = ParsePathError;

    fn from_str(path: &str) -> Result<Self, Self::Err> {
        let mut parts = path.split('/');
        let parsed = Self::parse_prefix(&mut parts)?;
        if parts.next().is_some() {
            return Err(ParsePathError::Extra("package"));
        }
        Ok(parsed)
    }
}

impl std::fmt::Display for PackagePath {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}/{}", self.repository, self.package)
    }
}

fn next_path_component<'a>(
    parts: &mut impl Iterator<Item = &'a str>,
    name: &'static str,
) -> Result<&'a str, ParsePathError> {
    let part = parts.next().ok_or(ParsePathError::Missing(name))?;
    if part.is_empty() {
        return Err(ParsePathError::Empty(name));
    }
    Ok(part)
}

#[cfg(test)]
mod tests {
    use proptest::prelude::*;

    use super::parse_asset_path;
    use super::parse_package_path;
    use super::parse_version_path;

    #[test]
    fn rejects_empty_or_ambiguous_package_components() {
        for path in [
            "",
            "repository",
            "/package",
            "repository/",
            "repository//package",
            "repository/package/",
            "repository/package/extra",
        ] {
            assert!(parse_package_path(path).is_err(), "accepted {path:?}");
        }
    }

    #[test]
    fn rejects_empty_or_ambiguous_version_components() {
        for path in [
            "",
            "repository",
            "repository/package",
            "/package/tag",
            "repository//tag",
            "repository/package/",
            "repository/package/tag/",
            "repository/package/tag/extra",
        ] {
            assert!(parse_version_path(path).is_err(), "accepted {path:?}");
        }
    }

    #[test]
    fn rejects_empty_or_ambiguous_asset_components() {
        for path in [
            "",
            "repository",
            "repository/package",
            "repository/package/tag",
            "/package/tag/file",
            "repository//tag/file",
            "repository/package//file",
            "repository/package/tag/",
            "repository/package/tag//file",
            "repository/package/tag/file/",
            "repository/package/tag/nested//file",
        ] {
            assert!(parse_asset_path(path).is_err(), "accepted {path:?}");
        }
    }

    proptest! {
        #[test]
        fn package_paths_round_trip(
            repository in "[a-z][a-z0-9_.-]{0,15}",
            package in "[a-z][a-z0-9_.-]{0,15}",
        ) {
            let input = format!("{repository}/{package}");
            let parsed = parse_package_path(&input).expect("generated path is valid");
            prop_assert_eq!(parsed.to_string(), input);
        }

        #[test]
        fn version_paths_round_trip(
            repository in "[a-z][a-z0-9_.-]{0,15}",
            package in "[a-z][a-z0-9_.-]{0,15}",
            tag in "[a-z][a-z0-9_.-]{0,15}",
        ) {
            let input = format!("{repository}/{package}/{tag}");
            let parsed = parse_version_path(&input).expect("generated path is valid");
            prop_assert_eq!(parsed.to_string(), input);
        }

        #[test]
        fn nested_asset_paths_round_trip(
            repository in "[a-z][a-z0-9_.-]{0,15}",
            package in "[a-z][a-z0-9_.-]{0,15}",
            tag in "[a-z][a-z0-9_.-]{0,15}",
            filename in prop::collection::vec("[a-z][a-z0-9_.-]{0,15}", 1..5),
        ) {
            let input = format!("{repository}/{package}/{tag}/{}", filename.join("/"));
            let parsed = parse_asset_path(&input).expect("generated path is valid");
            prop_assert_eq!(parsed.to_string(), input);
        }
    }
}
