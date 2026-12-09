//! Exports of the agent configuration.
//!
//! An export of the configuration describes a service like an export in the
//! manifest of a Rugix app. [`checked_exports`] applies the same rules: an export
//! with an invalid identifier or title, or with the identifier of a previous
//! export, is invalid. Like an integration with an invalid configuration, the
//! agent disables an invalid export, so that it neither reports the export nor
//! permits forwarding to its port. [`log_export_problems`] logs why when the agent
//! starts.
//!
//! Exports configured before identifiers existed only have the deprecated `name`,
//! which also serves as their title. Their paths were not checked, so the agent
//! ignores an invalid path with a warning instead of disabling the export.

use std::collections::HashSet;

use tracing::error;
use tracing::warn;

use super::Config;
use super::ExportConfig;
use super::HttpExportConfig;

/// HTTP export of the configuration that the agent applies.
pub(crate) struct HttpExport<'c> {
    pub(crate) config: &'c HttpExportConfig,
    /// Identifier, absent for exports configured only with the deprecated `name`.
    pub(crate) id: Option<&'c str>,
    pub(crate) title: &'c str,
    /// Path that clients open, absent if not configured or invalid.
    pub(crate) path: Option<&'c str>,
}

/// Check the exports of the configuration.
///
/// Returns each export in order, either as the agent applies it or with the
/// reason why the agent disables it.
pub(crate) fn checked_exports(config: &Config) -> Vec<Result<HttpExport<'_>, String>> {
    let mut ids = HashSet::new();
    config
        .exports
        .iter()
        .flatten()
        .map(|export| {
            let ExportConfig::Http(http) = export;
            let export = check_http_export(http)?;
            if let Some(id) = export.id
                && !ids.insert(id)
            {
                return Err(format!("duplicate export identifier {id:?}"));
            }
            Ok(export)
        })
        .collect()
}

/// Log why the agent disables exports, and warn about deprecated and ignored
/// settings.
pub(crate) fn log_export_problems(config: &Config) {
    for (index, export) in checked_exports(config).iter().enumerate() {
        match export {
            Err(reason) => error!(index, reason, "invalid export, the export is disabled"),
            Ok(export) => {
                #[allow(deprecated, reason = "warns about the deprecated setting")]
                let has_name = export.config.name.is_some();
                if has_name {
                    warn!(
                        index,
                        "`name` of exports is deprecated, use `id` and `title`"
                    );
                }
                if export.path.is_none()
                    && let Some(path) = &export.config.path
                {
                    warn!(
                        index,
                        path = path.as_str(),
                        "invalid path of export, ignoring it"
                    );
                }
            }
        }
    }
}

/// Check an HTTP export.
fn check_http_export(config: &HttpExportConfig) -> Result<HttpExport<'_>, String> {
    sidex::validation::validate(config).map_err(|report| report.to_string())?;
    let id = config.id.as_deref();
    #[allow(deprecated, reason = "the title falls back to the deprecated name")]
    let name = config.name.as_deref();
    let Some(fallback) = id.or(name) else {
        return Err("export requires `id`".to_owned());
    };
    let title = config.title.as_deref().or(name).unwrap_or(fallback);
    Ok(HttpExport {
        config,
        id,
        title,
        path: config.path.as_deref().filter(|path| is_valid_path(path)),
    })
}

/// Whether a path starts with a single `/` and contains no query, fragment, or
/// whitespace, with at most 1024 characters.
fn is_valid_path(path: &str) -> bool {
    path.starts_with('/')
        && !path.starts_with("//")
        && path.chars().count() <= 1024
        && !path
            .chars()
            .any(|character| matches!(character, '?' | '#') || character.is_whitespace())
}

#[cfg(test)]
mod tests {
    use super::Config;
    use super::checked_exports;

    /// Verifies that exports with the identifiers and titles of app exports
    /// apply, that exports with only the deprecated name keep working, and that
    /// invalid exports are disabled individually.
    #[test]
    fn exports_are_checked_individually() {
        let config: Config = toml::from_str(
            r#"
            fingerprint-script = "unused"

            [[exports]]
            protocol = "http"
            id = "dashboard"
            title = "Dashboard"
            port = 8080
            path = "/admin/"

            [[exports]]
            protocol = "http"
            name = "Web UI"
            port = 80
            path = "ui"

            [[exports]]
            protocol = "http"
            id = "Invalid"
            port = 8081

            [[exports]]
            protocol = "http"
            id = "dashboard"
            port = 8082

            [[exports]]
            protocol = "http"
            id = "empty-title"
            title = ""
            port = 8083

            [[exports]]
            protocol = "http"
            title = "Without Identifier"
            port = 8084
            "#,
        )
        .unwrap();
        let checked = checked_exports(&config);
        let applied = checked
            .iter()
            .flatten()
            .map(|export| (export.id, export.title, export.path))
            .collect::<Vec<_>>();
        assert_eq!(
            applied,
            [
                (Some("dashboard"), "Dashboard", Some("/admin/")),
                (None, "Web UI", None),
            ]
        );
        assert_eq!(checked.iter().filter(|export| export.is_err()).count(), 4);
    }
}
