//! GitLab token resolution.
//!
//! The token is never stored in config. It is read from the `GITLAB_TOKEN`
//! environment variable, then from the system keyring (one entry per GitLab
//! host, service name `gg`).

use std::fmt;

/// Environment variable holding the GitLab token.
pub const TOKEN_ENV_VAR: &str = "GITLAB_TOKEN";

/// Keyring service name. The keyring user is the GitLab host URL.
const KEYRING_SERVICE: &str = "gg";

#[derive(Debug, thiserror::Error)]
pub enum AuthError {
    #[error("no GitLab token for {host}: set {TOKEN_ENV_VAR} or run `gg auth login`")]
    NotFound { host: String },
    #[error("system keyring error")]
    Keyring(#[from] keyring::Error),
    #[error("token must not be empty")]
    EmptyToken,
}

/// Where a token was found.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TokenSource {
    Env,
    Keyring,
}

impl fmt::Display for TokenSource {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            TokenSource::Env => write!(f, "{TOKEN_ENV_VAR} environment variable"),
            TokenSource::Keyring => write!(f, "system keyring"),
        }
    }
}

/// A GitLab token. `Debug` does not print the secret.
#[derive(Clone, PartialEq, Eq)]
pub struct Token {
    secret: String,
    pub source: TokenSource,
}

impl Token {
    #[cfg(test)]
    pub fn new(secret: String, source: TokenSource) -> Self {
        Token { secret, source }
    }

    pub fn secret(&self) -> &str {
        &self.secret
    }
}

impl fmt::Debug for Token {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Token")
            .field("secret", &"<redacted>")
            .field("source", &self.source)
            .finish()
    }
}

/// Find the token for `host`: `GITLAB_TOKEN` first, then the system keyring.
pub fn resolve(host: &str) -> Result<Token, AuthError> {
    let env = std::env::var(TOKEN_ENV_VAR).ok();
    let token = resolve_with(env, || keyring_get(host), host)?;
    tracing::debug!(host, source = %token.source, "GitLab token found");
    Ok(token)
}

fn resolve_with(
    env: Option<String>,
    keyring: impl FnOnce() -> Result<Option<String>, AuthError>,
    host: &str,
) -> Result<Token, AuthError> {
    if let Some(secret) = env.as_deref().and_then(clean) {
        return Ok(Token {
            secret,
            source: TokenSource::Env,
        });
    }
    match keyring()?.as_deref().and_then(clean) {
        Some(secret) => Ok(Token {
            secret,
            source: TokenSource::Keyring,
        }),
        None => Err(AuthError::NotFound {
            host: host.to_string(),
        }),
    }
}

/// Store the token for `host` in the system keyring.
pub fn store(host: &str, token: &str) -> Result<(), AuthError> {
    let token = clean(token).ok_or(AuthError::EmptyToken)?;
    entry(host)?.set_password(&token)?;
    Ok(())
}

/// Remove the token for `host` from the system keyring. Returns `false` if there was none.
pub fn delete(host: &str) -> Result<bool, AuthError> {
    match entry(host)?.delete_credential() {
        Ok(()) => Ok(true),
        Err(keyring::Error::NoEntry) => Ok(false),
        Err(err) => Err(err.into()),
    }
}

fn keyring_get(host: &str) -> Result<Option<String>, AuthError> {
    match entry(host)?.get_password() {
        Ok(secret) => Ok(Some(secret)),
        Err(keyring::Error::NoEntry) => Ok(None),
        Err(err) => Err(err.into()),
    }
}

fn entry(host: &str) -> Result<keyring::Entry, AuthError> {
    Ok(keyring::Entry::new(KEYRING_SERVICE, host)?)
}

/// Trim the token, `None` if empty.
fn clean(token: &str) -> Option<String> {
    let token = token.trim();
    (!token.is_empty()).then(|| token.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    const HOST: &str = "https://gitlab.example.com";

    fn no_keyring() -> Result<Option<String>, AuthError> {
        Ok(None)
    }

    #[test]
    fn env_wins_over_keyring() {
        let token = resolve_with(
            Some("env-token".into()),
            || panic!("keyring must not be read"),
            HOST,
        )
        .unwrap();
        assert_eq!(token.secret(), "env-token");
        assert_eq!(token.source, TokenSource::Env);
    }

    #[test]
    fn falls_back_to_keyring() {
        let token = resolve_with(None, || Ok(Some("kr-token\n".into())), HOST).unwrap();
        assert_eq!(token.secret(), "kr-token");
        assert_eq!(token.source, TokenSource::Keyring);
    }

    #[test]
    fn blank_env_is_ignored() {
        let token = resolve_with(Some("  ".into()), || Ok(Some("kr".into())), HOST).unwrap();
        assert_eq!(token.source, TokenSource::Keyring);
    }

    #[test]
    fn not_found() {
        let err = resolve_with(None, no_keyring, HOST).unwrap_err();
        assert!(matches!(err, AuthError::NotFound { .. }));
        assert!(err.to_string().contains(HOST), "{err}");
    }

    #[test]
    fn keyring_errors_are_reported() {
        let err = resolve_with(None, || Err(keyring::Error::NoDefaultStore.into()), HOST);
        assert!(matches!(err, Err(AuthError::Keyring(_))));
    }

    #[test]
    fn debug_does_not_leak_secret() {
        let token = resolve_with(Some("glpat-secret".into()), no_keyring, HOST).unwrap();
        assert!(!format!("{token:?}").contains("glpat-secret"));
    }
}
