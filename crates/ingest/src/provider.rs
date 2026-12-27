use correlator::{CoverageEntry, ProdHit};
use serde::Deserialize;
use std::collections::HashMap;

// ---- Prometheus ----

#[derive(Deserialize)]
struct PromResponse {
    status: String,
    data: PromData,
}

#[derive(Deserialize)]
struct PromData {
    #[serde(default)]
    result: Vec<PromResult>,
}

#[derive(Deserialize)]
struct PromResult {
    metric: HashMap<String, String>,
    #[serde(default)]
    value: Option<(f64, String)>,
}

/// Parse a Prometheus instant-query JSON response into ProdHits.
/// Extracts file, line, endpoints (from label), and req_per_min.
/// Returns empty on non-success status or parse errors.
pub fn parse_prometheus(json: &str) -> Vec<ProdHit> {
    let mut out = Vec::new();
    let resp: PromResponse = match serde_json::from_str(json) {
        Ok(r) => r,
        Err(_) => return out,
    };
    if resp.status != "success" {
        return out;
    }
    for r in resp.data.result {
        let file = r.metric.get("file").cloned().unwrap_or_default();
        if file.is_empty() {
            continue;
        }
        let line: usize = r
            .metric
            .get("line")
            .and_then(|s| s.parse().ok())
            .unwrap_or(0);
        if line == 0 {
            continue;
        }
        let rate: f64 = r
            .value
            .as_ref()
            .and_then(|v| v.1.parse().ok())
            .unwrap_or(0.0);
        // endpoint from label (handler/path/endpoint), or empty if absent
        let endpoint = r
            .metric
            .get("handler")
            .or_else(|| r.metric.get("path"))
            .or_else(|| r.metric.get("endpoint"))
            .cloned()
            .unwrap_or_default();
        let endpoints = if endpoint.is_empty() {
            vec![]
        } else {
            vec![endpoint]
        };
        out.push(ProdHit {
            file,
            line,
            endpoints,
            req_per_min: rate * 60.0,
            err_rate: r
                .metric
                .get("err_rate")
                .and_then(|s| s.parse().ok())
                .unwrap_or(0.0),
        });
    }
    out
}

pub async fn fetch_prometheus(
    client: &reqwest::Client,
    tracker: &crate::github::RateLimitTracker,
    base_url: &str,
    query: &str,
) -> Result<Vec<ProdHit>, String> {
    tracker.throttle_if_needed().await;
    let url = format!(
        "{}/api/v1/query?query={}",
        base_url.trim_end_matches('/'),
        urlencoding::encode(query)
    );
    let resp = client
        .get(&url)
        .send()
        .await
        .map_err(|e| format!("fetch_prometheus: request failed: {e}"))?;
    tracker.observe(rate_limit_remaining(&resp), rate_limit_reset(&resp));
    let status = resp.status();
    let text = resp
        .text()
        .await
        .map_err(|e| format!("fetch_prometheus: read body failed: {e}"))?;
    if !status.is_success() {
        let detail: String = text.chars().take(500).collect();
        return Err(format!("fetch_prometheus: HTTP {status}: {detail}"));
    }
    Ok(parse_prometheus(&text))
}

/// Extract X-RateLimit-Remaining header if present (0 if absent/unset).
fn rate_limit_remaining(resp: &reqwest::Response) -> Option<u64> {
    resp.headers()
        .get("x-ratelimit-remaining")
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.parse::<u64>().ok())
}

/// Extract X-RateLimit-Reset (unix epoch) header if present.
fn rate_limit_reset(resp: &reqwest::Response) -> Option<u64> {
    resp.headers()
        .get("x-ratelimit-reset")
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.parse::<u64>().ok())
}

// ---- Codecov ----

/// Real Codecov API v2 response shape:
/// { "commit": { "totals": {...}, "files": { "path": { "coverage": [...], "misses": [...] } } } }
/// We also support a simplified shape: { "entries": [{ "file", "line", "tests" }] }
#[derive(Deserialize)]
struct CodecovFileCoverage {
    #[serde(default)]
    coverage: serde_json::Value,
    #[serde(default)]
    #[allow(dead_code)]
    misses: Vec<usize>,
}

#[derive(Deserialize)]
struct CodecovCommit {
    #[serde(default)]
    files: HashMap<String, CodecovFileCoverage>,
}

#[derive(Deserialize)]
struct CodecovResponse {
    #[serde(default)]
    commit: Option<CodecovCommit>,
    // simplified shape
    #[serde(default)]
    entries: Vec<CEntry>,
}

#[derive(Deserialize)]
struct CEntry {
    file: String,
    line: usize,
    #[serde(default)]
    tests: Vec<String>,
}

/// Parse a Codecov JSON response into CoverageEntries.
/// Supports both the real Codecov v2 shape and a simplified test shape.
pub fn parse_codecov(json: &str) -> Vec<CoverageEntry> {
    let mut out = Vec::new();
    let resp: CodecovResponse = match serde_json::from_str(json) {
        Ok(r) => r,
        Err(_) => return out,
    };

    // simplified shape
    for e in resp.entries {
        out.push(CoverageEntry {
            file: e.file,
            line: e.line,
            tests: e.tests,
        });
    }

    if let Some(commit) = resp.commit {
        for (file, cov) in commit.files {
            // coverage may be a list (1-based line index) or a sparse dict {line: count}
            if let Some(arr) = cov.coverage.as_array() {
                for (idx, hit) in arr.iter().enumerate() {
                    let count = hit.as_u64().unwrap_or(0);
                    if count > 0 {
                        out.push(CoverageEntry {
                            file: file.clone(),
                            line: idx + 1,
                            tests: vec![],
                        });
                    }
                }
            } else if let Some(obj) = cov.coverage.as_object() {
                for (k, v) in obj {
                    if let Ok(line) = k.parse::<usize>() {
                        let count = v.as_u64().unwrap_or(0);
                        if count > 0 {
                            out.push(CoverageEntry {
                                file: file.clone(),
                                line,
                                tests: vec![],
                            });
                        }
                    }
                }
            }
        }
    }

    out
}

/// Build the Codecov v2 coverage URL for a commit.
pub fn build_codecov_url(base_url: &str, owner: &str, repo: &str, sha: &str) -> String {
    format!(
        "{}/api/v2/repos/{}/{}/commits/{}/coverage/",
        base_url.trim_end_matches('/'),
        owner,
        repo,
        sha
    )
}

/// Fetch coverage from Codecov with optional auth token.
pub async fn fetch_codecov(
    client: &reqwest::Client,
    tracker: &crate::github::RateLimitTracker,
    base_url: &str,
    owner: &str,
    repo: &str,
    sha: &str,
    token: Option<&str>,
) -> Result<Vec<CoverageEntry>, String> {
    tracker.throttle_if_needed().await;
    let url = build_codecov_url(base_url, owner, repo, sha);
    let mut req = client.get(&url);
    if let Some(t) = token {
        req = req.header("Authorization", format!("Bearer {}", t));
    }
    let resp = req
        .send()
        .await
        .map_err(|e| format!("fetch_codecov: request failed: {e}"))?;
    tracker.observe(rate_limit_remaining(&resp), rate_limit_reset(&resp));
    let status = resp.status();
    let text = resp
        .text()
        .await
        .map_err(|e| format!("fetch_codecov: read body failed: {e}"))?;
    if !status.is_success() {
        return Err(format!("fetch_codecov: HTTP {}: {}", status, text));
    }
    Ok(parse_codecov(&text))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{Read, Write};
    use std::net::TcpListener;
    use std::thread;

    /// One-shot HTTP server returning the given status/body, for testing fetch
    /// error handling without external services.
    fn one_shot_server(status: u16, body: &'static str) -> (String, thread::JoinHandle<()>) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let handle = thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let mut buf = [0u8; 1024];
            let _ = stream.read(&mut buf);
            let resp = format!(
                "HTTP/1.1 {status} OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
            let _ = stream.write_all(resp.as_bytes());
            let _ = stream.flush();
        });
        (base, handle)
    }

    #[test]
    fn prometheus_parses_success() {
        let json = r#"{"status":"success","data":{"resultType":"vector","result":[{"metric":{"file":"a.rs","line":"5","handler":"/api"},"value":[1234567890.0,"10.5"]}]}}"#;
        let hits = parse_prometheus(json);
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].file, "a.rs");
        assert_eq!(hits[0].line, 5);
        assert!((hits[0].req_per_min - 630.0).abs() < 1e-9);
        assert_eq!(hits[0].endpoints, vec!["/api"]);
    }

    #[test]
    fn prometheus_skips_non_success() {
        let json = r#"{"status":"error","data":{"result":[]}}"#;
        let hits = parse_prometheus(json);
        assert!(hits.is_empty());
    }

    #[test]
    fn prometheus_skips_empty_file_or_zero_line() {
        let json = r#"{"status":"success","data":{"result":[{"metric":{"file":"","line":"5"},"value":[0,"1"]},{"metric":{"file":"a.rs","line":"0"},"value":[0,"1"]}]}}"#;
        let hits = parse_prometheus(json);
        assert!(hits.is_empty());
    }

    #[test]
    fn prometheus_handles_missing_value() {
        let json =
            r#"{"status":"success","data":{"result":[{"metric":{"file":"a.rs","line":"3"}}]}}"#;
        let hits = parse_prometheus(json);
        assert_eq!(hits.len(), 1);
        assert!((hits[0].req_per_min - 0.0).abs() < 1e-9);
    }

    #[test]
    fn prometheus_parses_malformed_json() {
        let hits = parse_prometheus("not json");
        assert!(hits.is_empty());
    }

    #[test]
    fn codecov_simplified_shape() {
        let json = r#"{"entries":[{"file":"a.rs","line":5,"tests":["t1","t2"]}]}"#;
        let entries = parse_codecov(json);
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].file, "a.rs");
        assert_eq!(entries[0].line, 5);
        assert_eq!(entries[0].tests, vec!["t1", "t2"]);
    }

    #[test]
    fn codecov_real_v2_shape() {
        let json = r#"{"commit":{"files":{"a.rs":{"coverage":[1,0,2,null],"misses":[]}}}}"#;
        let entries = parse_codecov(json);
        // lines 1 and 3 are covered (hit > 0), line 2 is 0 (not covered), line 4 is null (not tracked)
        assert_eq!(entries.len(), 2);
        assert_eq!(entries[0].file, "a.rs");
        assert_eq!(entries[0].line, 1);
        assert_eq!(entries[1].line, 3);
    }

    #[test]
    fn codecov_empty_response() {
        let entries = parse_codecov("{}");
        assert!(entries.is_empty());
    }

    #[test]
    fn build_codecov_url_format() {
        let url = build_codecov_url("http://codecov", "owner", "repo", "abc123");
        assert_eq!(
            url,
            "http://codecov/api/v2/repos/owner/repo/commits/abc123/coverage/"
        );
    }

    #[test]
    fn build_codecov_url_trims_trailing_slash() {
        let url = build_codecov_url("http://codecov/", "o", "r", "s");
        assert_eq!(url, "http://codecov/api/v2/repos/o/r/commits/s/coverage/");
    }

    #[tokio::test]
    async fn fetch_prometheus_errors_on_http_failure() {
        let client = reqwest::Client::new();
        let tracker = crate::github::RateLimitTracker::new();
        let (base, _handle) = one_shot_server(500, r#"{"status":"error"}"#);
        let err = fetch_prometheus(&client, &tracker, &base, "query")
            .await
            .unwrap_err();
        assert!(err.contains("HTTP 500"), "got {err}");
    }

    #[tokio::test]
    async fn fetch_codecov_errors_on_http_failure() {
        let client = reqwest::Client::new();
        let tracker = crate::github::RateLimitTracker::new();
        let (base, _handle) = one_shot_server(404, "not found");
        let err = fetch_codecov(&client, &tracker, &base, "o", "r", "sha", None)
            .await
            .unwrap_err();
        assert!(err.contains("HTTP 404"), "got {err}");
    }
}
