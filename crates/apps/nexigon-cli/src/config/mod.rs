//! Nexigon CLI configuration.

use std::fmt;
use std::str::FromStr;

use anyhow::Context;
use anyhow::bail;
use nexigon_client::ClientToken;
use nexigon_common::secure_file;
use nexigon_ids::AnyId;
use nexigon_ids::Id;
use nexigon_ids::ids::OrganizationApiToken;
use nexigon_ids::ids::UserToken;
use serde::Deserialize;
use serde::Deserializer;
use serde::Serialize;
use serde::Serializer;

/// Token accepted by the Nexigon CLI for authentication.
#[derive(Clone, PartialEq, Eq)]
pub enum AuthenticationToken {
    /// Organization-scoped API token.
    OrganizationApiToken(OrganizationApiToken),
    /// User-scoped access token.
    UserToken(UserToken),
}

impl fmt::Debug for AuthenticationToken {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::OrganizationApiToken(_) => {
                formatter.write_str("AuthenticationToken::OrganizationApiToken(<redacted>)")
            }
            Self::UserToken(_) => formatter.write_str("AuthenticationToken::UserToken(<redacted>)"),
        }
    }
}

/// Error returned when a CLI authentication token has an unsupported type.
#[derive(Debug, thiserror::Error)]
#[error("expected a Nexigon user token or organization API token")]
pub struct InvalidAuthenticationToken;

impl FromStr for AuthenticationToken {
    type Err = InvalidAuthenticationToken;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        match value.parse::<AnyId>() {
            Ok(AnyId::OrganizationApiToken(token)) => Ok(Self::OrganizationApiToken(token)),
            Ok(AnyId::UserToken(token)) => Ok(Self::UserToken(token)),
            _ => Err(InvalidAuthenticationToken),
        }
    }
}

impl Serialize for AuthenticationToken {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: Serializer,
    {
        match self {
            Self::OrganizationApiToken(token) => serializer.serialize_str(&token.stringify()),
            Self::UserToken(token) => serializer.serialize_str(&token.stringify()),
        }
    }
}

impl<'de> Deserialize<'de> for AuthenticationToken {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        use serde::de::Error;

        String::deserialize(deserializer)?
            .parse()
            .map_err(D::Error::custom)
    }
}

sidex::types::impl_text!(AuthenticationToken, |token| match token {
    AuthenticationToken::OrganizationApiToken(token) => token.stringify(),
    AuthenticationToken::UserToken(token) => token.stringify(),
});

impl From<AuthenticationToken> for ClientToken {
    fn from(token: AuthenticationToken) -> Self {
        match token {
            AuthenticationToken::OrganizationApiToken(token) => Self::OrganizationApiToken(token),
            AuthenticationToken::UserToken(token) => Self::UserToken(token),
        }
    }
}

sidex::include_bundle!(
    #[allow(warnings)]
    nexigon_cli as generated
);
pub use generated::config::*;

fn local_path() -> anyhow::Result<PathBuf> {
    let directory =
        std::env::current_dir().context("unable to determine current working directory")?;
    Ok(directory.join(".nexigon-cli.toml"))
}

fn user_path() -> Option<PathBuf> {
    std::env::home_dir().map(|home| home.join(".nexigon/cli.toml"))
}

/// Prefer an explicit path, then the current directory, then the user configuration.
fn config_path(path: Option<PathBuf>) -> anyhow::Result<PathBuf> {
    if let Some(path) = path {
        return Ok(path);
    }
    let local = local_path()?;
    if local.try_exists().context("checking local configuration")? {
        return Ok(local);
    }
    if let Some(path) = user_path()
        && path.try_exists().context("checking user configuration")?
    {
        return Ok(path);
    }
    bail!("unable to find configuration file")
}

/// Read credentials without following a symlink or printing the token on parse errors.
pub(crate) async fn load(path: Option<PathBuf>) -> anyhow::Result<Config> {
    let path = config_path(path)?;
    let bytes = secure_file::read_private(&path)
        .await
        .with_context(|| format!("reading configuration {path:?}"))?;
    let text = std::str::from_utf8(&bytes).context("config is not valid UTF-8")?;
    parse_config(text).with_context(|| format!("cannot parse config {path:?}"))
}

fn parse_config(text: &str) -> anyhow::Result<Config> {
    toml::from_str(text).map_err(|error| {
        // TOML diagnostics include the offending source line, which can contain a token.
        // Only pass through diagnostics that cannot contain values from the file.
        let message = error.message().trim();
        if matches!(message, "missing field `hub-url`" | "missing field `token`") {
            return anyhow::anyhow!("{message}");
        }
        if message.starts_with("token:") {
            return InvalidAuthenticationToken.into();
        }
        let line = error.span().map(|span| {
            text.as_bytes()[..span.start]
                .iter()
                .filter(|&&b| b == b'\n')
                .count()
                + 1
        });
        match line {
            Some(line) => anyhow::anyhow!("invalid configuration near line {line}"),
            None => {
                anyhow::anyhow!("expected hub-url and a Nexigon user or organization API token")
            }
        }
    })
}

/// Prompt on a blocking thread and save the credentials in the selected location.
pub(crate) async fn configure(local: bool) -> anyhow::Result<()> {
    let config_path = if local {
        local_path()?
    } else {
        user_path().context("unable to determine home directory")?
    };
    let config = tokio::task::spawn_blocking(|| -> anyhow::Result<Config> {
        let hub_url = dialoguer::Input::new()
            .with_prompt("Nexigon Hub URL")
            .default("https://eu.nexigon.cloud".to_owned())
            .interact()?;
        let token = dialoguer::Password::new()
            .with_prompt("User or Organization API Token")
            .interact()?;
        Ok(Config {
            hub_url: hub_url.into(),
            token: token.parse()?,
        })
    })
    .await??;
    secure_file::write_private(
        &config_path,
        toml::to_string_pretty(&config).context("serializing CLI configuration")?,
        !local,
    )
    .await
    .with_context(|| format!("unable to write config file: {config_path:?}"))?;

    Ok(())
}

#[cfg(test)]
mod tests {
    use nexigon_ids::Generate;
    use nexigon_ids::Id;
    use nexigon_ids::ids::DeploymentToken;
    use nexigon_ids::ids::OrganizationApiToken;
    use nexigon_ids::ids::UserToken;

    use super::AuthenticationToken;
    use super::Config;
    use super::parse_config;

    // Existing user-token configurations remain valid and serializable.
    #[test]
    fn user_token_config_round_trips() {
        let token = UserToken::generate();
        let config = Config {
            hub_url: "https://hub.example.test".into(),
            token: AuthenticationToken::UserToken(token.clone()),
        };

        let encoded = toml::to_string(&config).unwrap();
        let decoded: Config = toml::from_str(&encoded).unwrap();

        assert_eq!(decoded.token, AuthenticationToken::UserToken(token));
    }

    // Organization API tokens use the same configuration field as user tokens.
    #[test]
    fn organization_api_token_config_round_trips() {
        let token = OrganizationApiToken::generate();
        let config = Config {
            hub_url: "https://hub.example.test".into(),
            token: AuthenticationToken::OrganizationApiToken(token.clone()),
        };

        let encoded = toml::to_string(&config).unwrap();
        let decoded: Config = toml::from_str(&encoded).unwrap();

        assert_eq!(
            decoded.token,
            AuthenticationToken::OrganizationApiToken(token)
        );
    }

    // Deployment credentials cannot be used to authenticate an interactive CLI.
    #[test]
    fn deployment_tokens_are_rejected_without_exposing_the_secret() {
        let token = DeploymentToken::generate().stringify();

        let error = token.parse::<AuthenticationToken>().unwrap_err();

        assert!(!error.to_string().contains(&token));

        let text = format!("hub-url = 'https://hub.example.test'\ntoken = '{token}'");
        let error = parse_config(&text).unwrap_err();
        assert!(!format!("{error:#}").contains(&token));
        assert!(error.is::<super::InvalidAuthenticationToken>());
        let missing = parse_config("hub-url = 'https://hub.example.test'").unwrap_err();
        assert_eq!(missing.to_string(), "missing field `token`");

        let malformed = format!("{text} invalid");
        let error = parse_config(&malformed).unwrap_err();
        assert!(!format!("{error:#}").contains(&token));
        assert!(error.to_string().contains("line 2"));
    }

    // Diagnostics identify the token kind without disclosing the credential.
    #[test]
    fn debug_output_redacts_tokens() {
        let token = OrganizationApiToken::generate();
        let secret = token.stringify();

        let output = format!("{:?}", AuthenticationToken::OrganizationApiToken(token));

        assert!(!output.contains(&secret));
        assert!(output.contains("<redacted>"));
    }
}
