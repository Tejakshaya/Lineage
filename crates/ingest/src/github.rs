use jsonwebtoken::{encode, Algorithm, EncodingKey, Header};
use reqwest::header;
use serde::{Deserialize, Serialize};
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

/// Tracks GitHub API rate-limit state so callers respect per-installation
/// budgeting (5000/hr) and back off before hitting 429/secondary limits.
pub struct RateLimitTracker {
    remaining: AtomicUsize,
    reset_epoch: AtomicU64,
}

impl Default for RateLimitTracker {
    fn default() -> Self {
        Self::new()
    }
}

impl RateLimitTracker {
    pub fn new() -> Self {
        Self {
            remaining: AtomicUsize::new(usize::MAX),
            reset_epoch: AtomicU64::new(0),
        }
    }

    /// Observe limits from a response and return seconds to sleep before the
    /// next call (0 if not rate-limited).
    pub fn observe(&self, remaining: Option<u64>, reset: Option<u64>) -> u64 {
        if let Some(r) = remaining {
            self.remaining.store(r as usize, Ordering::Relaxed);
        }
        if let Some(reset) = reset {
            self.reset_epoch.store(reset, Ordering::Relaxed);
        }
        self.seconds_until_reset()
    }

    /// Seconds to wait before the next call, or 0 if we're not rate limited.
    pub fn seconds_until_reset(&self) -> u64 {
        let reset = self.reset_epoch.load(Ordering::Relaxed);
        if reset == 0 {
            return 0;
        }
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(0);
        reset.saturating_sub(now)
    }

    /// Sleep before the next call when the primary rate limit is exhausted
    /// (remaining == 0), until the reset timestamp. Deliberately does not sleep
    /// while tokens remain: GitHub returns 403/429 when a request would exceed
    /// the limit, and callers retry with backoff. When no reset timestamp is
    /// available yet, fall back to a short backoff instead of spinning.
    pub async fn throttle_if_needed(&self) {
        if self.remaining.load(Ordering::Relaxed) == 0 {
            let wait = self.seconds_until_reset();
            if wait > 0 {
                tokio::time::sleep(Duration::from_secs(wait.max(1))).await;
            } else {
                tokio::time::sleep(Duration::from_secs(1)).await;
            }
        }
    }
}

/// Extract rate-limit headers from a response and (optionally) record them.
fn rate_limit_headers(resp: &reqwest::Response) -> (Option<u64>, Option<u64>) {
    let remaining = resp
        .headers()
        .get(header::HeaderName::from_static("x-ratelimit-remaining"))
        .and_then(|v| v.to_str().ok())
        .and_then(|s| s.parse::<u64>().ok());
    let reset = resp
        .headers()
        .get(header::HeaderName::from_static("x-ratelimit-reset"))
        .and_then(|v| v.to_str().ok())
        .and_then(|s| s.parse::<u64>().ok());
    (remaining, reset)
}

#[derive(Serialize)]
struct Claims {
    iat: usize,
    exp: usize,
    iss: String,
}

pub fn make_jwt(app_id: &str, pem: &str) -> Result<String, jsonwebtoken::errors::Error> {
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as usize)
        .unwrap_or(0);
    let claims = Claims {
        iat: now,
        exp: now + 480, // 8 minutes; GitHub hard limit is iat→exp ≤ 600s,
        // leave margin for clock skew and network delay.
        iss: app_id.to_string(),
    };
    let key = EncodingKey::from_rsa_pem(pem.as_bytes())?;
    encode(&Header::new(Algorithm::RS256), &claims, &key)
}

#[derive(Deserialize)]
pub struct TokenResp {
    pub token: String,
}

pub async fn installation_token(
    client: &reqwest::Client,
    tracker: &RateLimitTracker,
    api_base: &str,
    jwt: &str,
    installation_id: u64,
) -> Result<String, reqwest::Error> {
    tracker.throttle_if_needed().await;
    let url = format!("{api_base}/app/installations/{installation_id}/access_tokens");
    let resp = client
        .post(&url)
        .bearer_auth(jwt)
        .header("Accept", "application/vnd.github+json")
        .send()
        .await?;
    let (remaining, reset) = rate_limit_headers(&resp);
    tracker.observe(remaining, reset);
    let resp: TokenResp = resp.error_for_status()?.json().await?;
    Ok(resp.token)
}

pub async fn fetch_pr_base_sha(
    client: &reqwest::Client,
    tracker: &RateLimitTracker,
    api_base: &str,
    token: &str,
    owner: &str,
    repo: &str,
    pr: u64,
) -> Result<String, reqwest::Error> {
    tracker.throttle_if_needed().await;
    #[derive(serde::Deserialize)]
    struct Base {
        sha: String,
    }
    #[derive(serde::Deserialize)]
    struct Pr {
        base: Base,
    }
    let url = format!("{api_base}/repos/{owner}/{repo}/pulls/{pr}");
    let resp = client
        .get(&url)
        .bearer_auth(token)
        .header("Accept", "application/vnd.github+json")
        .send()
        .await?;
    let (remaining, reset) = rate_limit_headers(&resp);
    tracker.observe(remaining, reset);
    let pr: Pr = resp.error_for_status()?.json().await?;
    Ok(pr.base.sha)
}
/// Maximum diff size to fetch from GitHub. Prevents a massive PR from OOMing
/// the ingest process.
const MAX_DIFF_SIZE: usize = 1_048_576; // 1 MiB

pub async fn fetch_pr_diff(
    client: &reqwest::Client,
    tracker: &RateLimitTracker,
    api_base: &str,
    token: &str,
    owner: &str,
    repo: &str,
    pr: u64,
) -> Result<String, String> {
    tracker.throttle_if_needed().await;
    let url = format!("{api_base}/repos/{owner}/{repo}/pulls/{pr}");
    let resp = client
        .get(&url)
        .bearer_auth(token)
        .header("Accept", "application/vnd.github.v3.diff")
        .send()
        .await
        .map_err(|e| format!("fetch_pr_diff: request failed: {e}"))?;
    let (remaining, reset) = rate_limit_headers(&resp);
    tracker.observe(remaining, reset);

    let status_check = resp
        .error_for_status()
        .map_err(|e| format!("fetch_pr_diff: {e}"))?;

    // Check content-length before reading the body.
    if let Some(len) = status_check.content_length() {
        if len as usize > MAX_DIFF_SIZE {
            return Err(format!(
                "fetch_pr_diff: content-length {len} exceeds limit {MAX_DIFF_SIZE}"
            ));
        }
    }

    let bytes = status_check
        .bytes()
        .await
        .map_err(|e| format!("fetch_pr_diff: {e}"))?;
    if bytes.len() > MAX_DIFF_SIZE {
        return Err(format!(
            "fetch_pr_diff: body {} exceeds limit {}",
            bytes.len(),
            MAX_DIFF_SIZE
        ));
    }
    Ok(String::from_utf8_lossy(&bytes).to_string())
}

#[allow(clippy::too_many_arguments)]
pub async fn create_check_run(
    client: &reqwest::Client,
    tracker: &RateLimitTracker,
    api_base: &str,
    token: &str,
    owner: &str,
    repo: &str,
    sha: &str,
    title: &str,
    summary: &str,
    annotations: &[(&str, i64, &str)],
) -> Result<i64, String> {
    create_check_run_at(
        api_base,
        client,
        tracker,
        token,
        owner,
        repo,
        sha,
        title,
        summary,
        annotations,
    )
    .await
}

/// Create a check run, retrying on 429/403 with backoff. Returns `Err` if the
/// check run cannot be created after retries, so callers must not treat failure
/// as success (previously returned `Ok(None)` and silently marked the job done).
#[allow(clippy::too_many_arguments)]
pub async fn create_check_run_at(
    api_base: &str,
    client: &reqwest::Client,
    tracker: &RateLimitTracker,
    token: &str,
    owner: &str,
    repo: &str,
    sha: &str,
    title: &str,
    summary: &str,
    annotations: &[(&str, i64, &str)],
) -> Result<i64, String> {
    let ann: Vec<_> = annotations.iter().map(|(f, l, m)| serde_json::json!({
        "path": f, "start_line": l, "end_line": l, "annotation_level": "notice", "message": m
    })).collect();
    let body = serde_json::json!({
        "name": title,
        "head_sha": sha,
        "status": "completed",
        "conclusion": "success",
        "output": { "title": title, "summary": summary, "annotations": ann }
    });
    let url = format!("{api_base}/repos/{}/{}/check-runs", owner, repo);
    let mut last_err = String::from("create_check_run failed after 4 attempts");
    for attempt in 0..4u32 {
        tracker.throttle_if_needed().await;
        let resp = client
            .post(&url)
            .bearer_auth(token)
            .header("Accept", "application/vnd.github+json")
            .json(&body)
            .send()
            .await
            .map_err(|e| format!("create_check_run: request failed: {e}"))?;
        let (remaining, reset) = rate_limit_headers(&resp);
        tracker.observe(remaining, reset);
        if resp.status().is_success() {
            let v: serde_json::Value = resp.json().await.unwrap_or_default();
            if let Some(id) = v.get("id").and_then(|x| x.as_i64()) {
                return Ok(id);
            }
            return Err("create_check_run: 2xx response missing id".to_string());
        }
        let status = resp.status().as_u16();
        if status == 429 || status == 403 {
            last_err = format!(
                "create_check_run: HTTP {status} (attempt {}/{})",
                attempt + 1,
                4
            );
            tokio::time::sleep(std::time::Duration::from_secs(1u64 << attempt)).await;
            continue;
        }
        let detail = resp.text().await.unwrap_or_default();
        return Err(format!("create_check_run: HTTP {status}: {detail}"));
    }
    Err(last_err)
}

#[allow(clippy::too_many_arguments)]
pub async fn update_check_run(
    client: &reqwest::Client,
    tracker: &RateLimitTracker,
    api_base: &str,
    token: &str,
    owner: &str,
    repo: &str,
    run_id: i64,
    summary: &str,
    annotations: &[(&str, i64, &str)],
) -> Result<(), String> {
    tracker.throttle_if_needed().await;
    let url = format!("{api_base}/repos/{owner}/{repo}/check-runs/{run_id}");
    let ann: Vec<_> = annotations
        .iter()
        .map(|(f, l, m)| {
            serde_json::json!({
                "path": f, "start_line": l, "end_line": l, "annotation_level": "notice", "message": m
            })
        })
        .collect();
    let body = serde_json::json!({
        "output": { "title": "Lineage", "summary": summary, "annotations": ann }
    });
    let mut last_err = String::from("update_check_run failed after 4 attempts");
    for attempt in 0..4u32 {
        tracker.throttle_if_needed().await;
        let resp = client
            .patch(&url)
            .bearer_auth(token)
            .header("Accept", "application/vnd.github+json")
            .json(&body)
            .send()
            .await
            .map_err(|e| format!("update_check_run: request failed: {e}"))?;
        let (remaining, reset) = rate_limit_headers(&resp);
        tracker.observe(remaining, reset);
        if resp.status().is_success() {
            return Ok(());
        }
        let status = resp.status().as_u16();
        if status == 429 || status == 403 {
            last_err = format!(
                "update_check_run: HTTP {status} (attempt {}/{})",
                attempt + 1,
                4
            );
            tokio::time::sleep(std::time::Duration::from_secs(1u64 << attempt)).await;
            continue;
        }
        let detail = resp.text().await.unwrap_or_default();
        return Err(format!("update_check_run: HTTP {status}: {detail}"));
    }
    Err(last_err)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{Read, Write};
    use std::net::TcpListener;
    use std::thread;

    /// Throwaway HTTP server that responds to requests in sequence with the
    /// given (status, body) pairs, then keeps returning the last response so
    /// retry loops always get an answer.
    struct MockApi {
        base: String,
    }

    impl MockApi {
        fn start(responses: Vec<(u16, String)>) -> MockApi {
            let listener = TcpListener::bind("127.0.0.1:0").unwrap();
            let base = format!("http://{}", listener.local_addr().unwrap());
            let thread_responses = responses.clone();
            thread::spawn(move || {
                for i in 0..8 {
                    let (mut stream, _) = match listener.accept() {
                        Ok(s) => s,
                        Err(_) => break,
                    };
                    let mut buf = [0u8; 4096];
                    let _ = stream.read(&mut buf);
                    let (status, body) = thread_responses
                        .get(i)
                        .cloned()
                        .or_else(|| thread_responses.last().cloned())
                        .unwrap_or((500, "{}".into()));
                    let resp = format!(
                        "HTTP/1.1 {} OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                        status,
                        body.len(),
                        body
                    );
                    let _ = stream.write_all(resp.as_bytes());
                    let _ = stream.flush();
                    let _ = stream.shutdown(std::net::Shutdown::Write);
                }
            });
            MockApi { base }
        }
    }

    #[test]
    fn make_jwt_bad_key_errors() {
        assert!(make_jwt("1", "not-a-key").is_err());
    }

    #[tokio::test]
    async fn create_check_run_2xx_without_id_is_error() {
        // Regression: previously a 2xx without an id returned Ok(None) silently.
        let api = MockApi::start(vec![(200, "{}".to_string())]);
        let client = reqwest::Client::new();
        let tracker = RateLimitTracker::new();
        let res = create_check_run_at(
            &api.base,
            &client,
            &tracker,
            "tok",
            "owner",
            "repo",
            "sha1",
            "Lineage",
            "sum",
            &[("a.rs", 1, "m")],
        )
        .await;
        assert!(res.is_err(), "expected Err, got Ok({:?})", res.ok());
    }

    #[tokio::test]
    async fn create_check_run_retries_429_then_succeeds() {
        let api = MockApi::start(vec![
            (429, "{}".to_string()),
            (200, r#"{"id": 42}"#.to_string()),
        ]);
        let client = reqwest::Client::new();
        let tracker = RateLimitTracker::new();
        let res = create_check_run_at(
            &api.base,
            &client,
            &tracker,
            "tok",
            "owner",
            "repo",
            "sha1",
            "Lineage",
            "sum",
            &[],
        )
        .await;
        assert_eq!(res, Ok(42));
    }

    #[tokio::test]
    async fn fetch_pr_diff_rejects_oversized_body() {
        // Body larger than MAX_DIFF_SIZE (1 MiB) must be rejected even with a
        // 2xx status and correct content-length.
        let big = "x".repeat(MAX_DIFF_SIZE + 1);
        let api = MockApi::start(vec![(200, big)]);
        let client = reqwest::Client::new();
        let tracker = RateLimitTracker::new();
        let res = fetch_pr_diff(&client, &tracker, &api.base, "tok", "owner", "repo", 1).await;
        assert!(res.is_err(), "expected Err for oversized diff, got Ok");
    }

    #[tokio::test]
    async fn fetch_pr_diff_accepts_under_limit() {
        let api = MockApi::start(vec![(200, "diff content".to_string())]);
        let client = reqwest::Client::new();
        let tracker = RateLimitTracker::new();
        let res = fetch_pr_diff(&client, &tracker, &api.base, "tok", "owner", "repo", 1).await;
        assert_eq!(res, Ok("diff content".to_string()));
    }

    #[tokio::test]
    async fn update_check_run_retries_429_then_succeeds() {
        let api = MockApi::start(vec![(429, "{}".to_string()), (200, "".to_string())]);
        let client = reqwest::Client::new();
        let tracker = RateLimitTracker::new();
        let res = update_check_run(
            &client,
            &tracker,
            &api.base,
            "tok",
            "owner",
            "repo",
            42,
            "sum",
            &[],
        )
        .await;
        assert!(res.is_ok());
    }
}
