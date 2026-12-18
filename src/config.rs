use anyhow::{Context, Result, ensure};
use base64::Engine as _;

pub struct Config {
    pub github_client_id: String,
    pub github_client_secret: String,
    pub github_redirect_url: String,
    pub session_key: Vec<u8>,
    pub database_url: String,
    pub editor_whitelist: Vec<String>,
    pub port: u16,
    /// Serves Prometheus metrics on this port when set; keep it off the public ingress.
    pub metrics_port: Option<u16>,
    /// Debug builds only: sign in as this handle without GitHub, for local testing.
    pub dev_login: Option<String>,
}

/// A GitHub handle as stored: no surrounding space or leading '@', lowercase.
pub fn handle(s: &str) -> String {
    s.trim().trim_start_matches('@').to_lowercase()
}

fn var(name: &str) -> Result<String> {
    std::env::var(name).with_context(|| format!("{name} is not set"))
}

impl Config {
    pub fn from_env() -> Result<Self> {
        let session_key = base64::engine::general_purpose::STANDARD
            .decode(var("SESSION_KEY")?.trim())
            .context("SESSION_KEY is not valid base64")?;
        ensure!(
            session_key.len() >= 64,
            "SESSION_KEY must decode to at least 64 bytes"
        );

        let dev_login = std::env::var("DEV_LOGIN")
            .ok()
            .map(|h| handle(&h))
            .filter(|h| !h.is_empty() && cfg!(debug_assertions));
        // The GitHub App is optional while dev login stands in for it.
        let github = |name| match dev_login {
            Some(_) => Ok(std::env::var(name).unwrap_or_default()),
            None => var(name),
        };

        Ok(Self {
            github_client_id: github("GITHUB_CLIENT_ID")?,
            github_client_secret: github("GITHUB_CLIENT_SECRET")?,
            github_redirect_url: github("GITHUB_REDIRECT_URL")?,
            session_key,
            database_url: var("DATABASE_URL")?,
            editor_whitelist: std::env::var("EDITOR_WHITELIST")
                .unwrap_or_default()
                .split(',')
                .map(handle)
                .filter(|h| !h.is_empty())
                .collect(),
            port: std::env::var("PORT")
                .ok()
                .and_then(|p| p.parse().ok())
                .unwrap_or(3000),
            // A typo must fail loudly: silently missing metrics mean alerts that never fire.
            metrics_port: match std::env::var("METRICS_PORT") {
                Ok(p) if !p.trim().is_empty() => Some(
                    p.trim()
                        .parse()
                        .context("METRICS_PORT is not a port number")?,
                ),
                _ => None,
            },
            dev_login,
        })
    }

    /// Secure cookies only over https, so login still works on http://localhost.
    pub fn secure_cookies(&self) -> bool {
        self.github_redirect_url.starts_with("https://")
    }
}
