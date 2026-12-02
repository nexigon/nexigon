//! Units to which the integration denies access.
//!
//! [`UnitAccess`] decides whether the integration may report a unit and
//! whether it may change it. The agent configuration denies access to units
//! by name or pattern. The integration never changes the agent's own unit,
//! because stopping it would end the agent, and restarting it would end the
//! command that restarts it.

use nexigon_api::types::systemd::SystemdUnitErrorCode;

/// Access of the integration to units.
#[derive(Debug, Clone, Default)]
pub(crate) struct UnitAccess {
    /// Unit names and patterns to which access is denied.
    deny: Vec<String>,
    /// Unit that runs the agent, if any.
    own_unit: Option<String>,
}

/// Why the integration denies access to a unit.
#[derive(Debug, Clone, thiserror::Error)]
pub(crate) enum AccessDenied {
    #[error("the agent configuration denies access to {0}")]
    Denied(String),
    #[error("{0} runs Nexigon Agent, which the integration does not change")]
    Protected(String),
}

impl AccessDenied {
    pub(crate) fn code(&self) -> SystemdUnitErrorCode {
        match self {
            Self::Denied(_) => SystemdUnitErrorCode::Denied,
            Self::Protected(_) => SystemdUnitErrorCode::Protected,
        }
    }
}

impl UnitAccess {
    pub(crate) fn new(deny: Vec<String>, own_unit: Option<String>) -> Self {
        Self { deny, own_unit }
    }

    /// Whether the integration may report the unit with the given name.
    pub(crate) fn check_read(&self, name: &str) -> Result<(), AccessDenied> {
        if self.deny.iter().any(|pattern| matches(pattern, name)) {
            return Err(AccessDenied::Denied(name.to_owned()));
        }
        Ok(())
    }

    /// Whether the integration may change a readable unit with the given
    /// names, which it may unless one of them is the agent's own unit.
    ///
    /// A unit may have several names: the name under which it is requested
    /// and its primary name, which differ for aliases.
    pub(crate) fn check_protected(&self, names: &[&str]) -> Result<(), AccessDenied> {
        match names
            .iter()
            .find(|name| self.own_unit.as_deref() == Some(**name))
        {
            Some(name) => Err(AccessDenied::Protected((*name).to_owned())),
            None => Ok(()),
        }
    }
}

/// Whether a unit name matches a pattern, in which `*` matches any sequence of
/// characters and `?` matches one character.
fn matches(pattern: &str, name: &str) -> bool {
    let pattern = pattern.chars().collect::<Vec<_>>();
    let name = name.chars().collect::<Vec<_>>();
    let (mut p, mut n) = (0, 0);
    // Position after the last `*` and the name position it was tried at.
    let mut backtrack = None;
    while n < name.len() {
        match pattern.get(p) {
            Some('*') => {
                p += 1;
                backtrack = Some((p, n));
            }
            Some(&c) if c == '?' || c == name[n] => {
                p += 1;
                n += 1;
            }
            _ => match backtrack {
                Some((after_star, tried)) => {
                    p = after_star;
                    n = tried + 1;
                    backtrack = Some((after_star, n));
                }
                None => return false,
            },
        }
    }
    pattern[p..].iter().all(|&c| c == '*')
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Patterns match names with `*` and `?` wildcards.
    #[test]
    fn patterns_match_wildcards() {
        assert!(matches("getty@*.service", "getty@tty1.service"));
        assert!(matches("*", "anything.timer"));
        assert!(matches("*.timer", "logrotate.timer"));
        assert!(!matches("*.timer", "logrotate.service"));
        assert!(matches("tty?.service", "tty1.service"));
        assert!(!matches("tty?.service", "tty10.service"));
        assert!(matches("a*b*c", "aXXbYYc"));
        assert!(!matches("a*b*c", "aXXbYY"));
    }

    /// Denied units cannot be read, and the agent's own unit can be read but
    /// not changed.
    #[test]
    fn access_denies_patterns_and_protects_own_unit() {
        let access = UnitAccess::new(
            vec!["sshd.service".into(), "secret-*".into()],
            Some("nexigon-agent.service".into()),
        );
        assert!(access.check_read("app.service").is_ok());
        assert!(access.check_protected(&["app.service"]).is_ok());
        assert!(matches!(
            access.check_read("sshd.service"),
            Err(AccessDenied::Denied(name)) if name == "sshd.service"
        ));
        assert!(access.check_read("secret-vault.service").is_err());
        assert!(access.check_read("nexigon-agent.service").is_ok());
        assert!(matches!(
            access.check_protected(&["agent.service", "nexigon-agent.service"]),
            Err(AccessDenied::Protected(_))
        ));
    }
}
