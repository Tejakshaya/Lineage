use std::sync::Arc;
use storage::Storage;
use zeroize::Zeroize;

use crate::github::RateLimitTracker;

/// A sensitive string whose bytes are overwritten when dropped, to shrink the
/// window in which a plaintext secret (e.g. a GitHub App RSA private key)
/// lives in process memory.
///
/// WARNING: Best-effort with respect to the original `String` passed to
/// [`SecretString::new`] (it may linger elsewhere, e.g. in env vars visible
/// via /proc/<pid>/environ) and to the allocator keeping pages in RAM or
/// swap. The buffer itself is zeroized via the `zeroize` crate. This only
/// hardens in-process memory; it is not a security boundary.
pub struct SecretString(Vec<u8>);

impl SecretString {
    pub fn new(s: impl Into<String>) -> Self {
        Self(s.into().into_bytes())
    }
    pub fn expose(&self) -> &str {
        std::str::from_utf8(&self.0).unwrap_or("")
    }
}

impl Drop for SecretString {
    fn drop(&mut self) {
        // zeroize zeroes the buffer in a way that resists LLVM elision.
        self.0.zeroize();
    }
}

#[derive(Clone)]
pub struct Config {
    pub sse_token: Option<String>,
    pub database_url: String,
    pub webhook_secret: Option<String>,
    pub app_id: Option<String>,
    pub private_key: Option<Arc<SecretString>>,
    pub installation_id: Option<String>,
    pub prometheus_url: Option<String>,
    pub prometheus_query: Option<String>,
    pub codecov_url: Option<String>,
    pub codecov_token: Option<String>,
    pub github_token: Option<String>,
    pub github_client: Arc<reqwest::Client>,
    pub github_api_base_url: String,
    pub rate_limit_tracker: Arc<RateLimitTracker>,
    pub storage: Option<Arc<Storage>>,
}

const DEFAULT_DATABASE_URL: &str = "sqlite:///tmp/lineage.db?mode=rwc";
const DEFAULT_GITHUB_API_BASE_URL: &str = "https://api.github.com";

impl std::fmt::Debug for Config {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Config")
            .field("sse_token", &"[redacted]")
            .field("database_url", &self.database_url)
            .field("webhook_secret", &"[redacted]")
            .field("app_id", &"[redacted]")
            .field("private_key", &"[redacted]")
            .field("installation_id", &"[redacted]")
            .field("prometheus_url", &self.prometheus_url)
            .field("prometheus_query", &self.prometheus_query)
            .field("codecov_url", &self.codecov_url)
            .field("codecov_token", &"[redacted]")
            .field("github_api_base_url", &self.github_api_base_url)
            .field("storage", &"[redacted]")
            .finish()
    }
}

fn timed_github_client() -> Arc<reqwest::Client> {
    Arc::new(
        reqwest::Client::builder()
            .timeout(std::time::Duration::from_secs(30))
            .build()
            .unwrap_or_default(),
    )
}

impl Config {
    pub fn from_env() -> Self {
        Self {
            sse_token: std::env::var("SSE_TOKEN").ok(),
            database_url: std::env::var("DATABASE_URL")
                .unwrap_or_else(|_| DEFAULT_DATABASE_URL.to_string()),
            webhook_secret: std::env::var("WEBHOOK_SECRET").ok(),
            app_id: std::env::var("APP_ID").ok(),
            private_key: std::env::var("PRIVATE_KEY")
                .ok()
                .map(SecretString::new)
                .map(Arc::new),
            installation_id: std::env::var("INSTALLATION_ID").ok(),
            github_token: std::env::var("GITHUB_TOKEN").ok(),
            prometheus_url: std::env::var("PROMETHEUS_URL").ok(),
            prometheus_query: std::env::var("PROMETHEUS_QUERY").ok(),
            codecov_url: std::env::var("CODECOV_URL").ok(),
            codecov_token: std::env::var("CODECOV_TOKEN").ok(),
            github_client: timed_github_client(),
            github_api_base_url: std::env::var("GITHUB_API_BASE_URL")
                .unwrap_or_else(|_| DEFAULT_GITHUB_API_BASE_URL.to_string()),
            rate_limit_tracker: Arc::new(RateLimitTracker::new()),
            storage: None,
        }
    }

    pub fn for_test() -> Self {
        Self {
            sse_token: Some("test-sse-token".into()),
            database_url: DEFAULT_DATABASE_URL.to_string(),
            webhook_secret: Some("test-webhook-secret".into()),
            app_id: Some("test-app-id".into()),
            private_key: Some(Arc::new(SecretString::new("test-private-key"))),
            installation_id: Some("123".into()),
            github_token: Some("test-github-token".into()),
            prometheus_url: Some("http://test-prometheus".into()),
            prometheus_query: Some(
                "# requires custom file/line labels; virtually no production setup emits these"
                    .into(),
            ),
            codecov_url: Some("http://test-codecov".into()),
            codecov_token: Some("test-codecov-token".into()),
            github_client: timed_github_client(),
            github_api_base_url: DEFAULT_GITHUB_API_BASE_URL.to_string(),
            rate_limit_tracker: Arc::new(RateLimitTracker::new()),
            storage: None,
        }
    }

    pub fn has_github_credentials(&self) -> bool {
        self.github_token.is_some()
            || (self.app_id.is_some()
                && self.private_key.is_some()
                && self.installation_id.is_some())
    }

    pub fn has_prometheus(&self) -> bool {
        self.prometheus_url.is_some()
    }

    pub fn has_codecov(&self) -> bool {
        self.codecov_url.is_some()
    }
}

impl Default for Config {
    fn default() -> Self {
        Self::from_env()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;

    static ENV_MUTEX: Mutex<()> = Mutex::new(());

    fn clear_env() {
        for var in [
            "SSE_TOKEN",
            "DATABASE_URL",
            "WEBHOOK_SECRET",
            "APP_ID",
            "PRIVATE_KEY",
            "INSTALLATION_ID",
            "PROMETHEUS_URL",
            "PROMETHEUS_QUERY",
            "CODECOV_URL",
            "CODECOV_TOKEN",
            "GITHUB_TOKEN",
        ] {
            std::env::remove_var(var);
        }
    }

    #[test]
    fn config_from_env_uses_defaults_when_vars_missing() {
        let _guard = ENV_MUTEX.lock().unwrap();
        clear_env();
        let cfg = Config::from_env();
        assert_eq!(cfg.database_url, DEFAULT_DATABASE_URL);
        assert!(cfg.sse_token.is_none());
        assert!(cfg.webhook_secret.is_none());
        assert!(!cfg.has_github_credentials());
        assert!(!cfg.has_prometheus());
        assert!(!cfg.has_codecov());
    }

    #[test]
    fn config_from_env_reads_all_vars() {
        let _guard = ENV_MUTEX.lock().unwrap();
        clear_env();
        std::env::set_var("SSE_TOKEN", "tok");
        std::env::set_var("DATABASE_URL", "sqlite://test.db");
        std::env::set_var("WEBHOOK_SECRET", "sec");
        std::env::set_var("APP_ID", "aid");
        std::env::set_var("PRIVATE_KEY", "pk");
        std::env::set_var("INSTALLATION_ID", "42");
        std::env::set_var("PROMETHEUS_URL", "http://prom");
        std::env::set_var("CODECOV_URL", "http://cov");
        std::env::set_var("CODECOV_TOKEN", "covtok");
        let cfg = Config::from_env();
        assert_eq!(cfg.sse_token, Some("tok".into()));
        assert_eq!(cfg.database_url, "sqlite://test.db");
        assert_eq!(cfg.webhook_secret, Some("sec".into()));
        assert_eq!(cfg.app_id, Some("aid".into()));
        assert_eq!(cfg.private_key.as_ref().map(|s| s.expose()), Some("pk"));
        assert_eq!(cfg.installation_id, Some("42".into()));
        assert_eq!(cfg.prometheus_url, Some("http://prom".into()));
        assert_eq!(cfg.codecov_url, Some("http://cov".into()));
        assert_eq!(cfg.codecov_token, Some("covtok".into()));
        assert!(cfg.has_github_credentials());
        assert!(cfg.has_prometheus());
        assert!(cfg.has_codecov());
        clear_env();
    }

    #[test]
    fn config_for_test_has_all_fields() {
        let cfg = Config::for_test();
        assert_eq!(cfg.sse_token, Some("test-sse-token".into()));
        assert_eq!(cfg.database_url, DEFAULT_DATABASE_URL);
        assert_eq!(cfg.webhook_secret, Some("test-webhook-secret".into()));
        assert!(cfg.has_github_credentials());
        assert!(cfg.has_prometheus());
        assert!(cfg.has_codecov());
    }
}
