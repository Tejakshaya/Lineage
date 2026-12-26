use jsonwebtoken::{encode, Algorithm, EncodingKey, Header};
use serde::{Deserialize, Serialize};
use std::time::{SystemTime, UNIX_EPOCH};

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
        exp: now + 600,
        iss: app_id.to_string(),
    };
    let key = EncodingKey::from_rsa_pem(pem.as_bytes())?;
    encode(&Header::new(Algorithm::RS256), &claims, &key)
}

#[derive(Deserialize)]
pub struct TokenResp {
    pub token: String,
}

pub async fn installation_token(jwt: &str, installation_id: u64) -> Result<String, reqwest::Error> {
    let url = format!(
        "https://api.github.com/app/installations/{}/access_tokens",
        installation_id
    );
    let resp: TokenResp = reqwest::Client::new()
        .post(&url)
        .bearer_auth(jwt)
        .header("Accept", "application/vnd.github+json")
        .send()
        .await?
        .error_for_status()?
        .json()
        .await?;
    Ok(resp.token)
}

pub async fn fetch_pr_base_sha(
    token: &str,
    owner: &str,
    repo: &str,
    pr: u64,
) -> Result<String, reqwest::Error> {
    #[derive(serde::Deserialize)]
    struct Base {
        sha: String,
    }
    #[derive(serde::Deserialize)]
    struct Pr {
        base: Base,
    }
    let url = format!(
        "https://api.github.com/repos/{}/{}/pulls/{}",
        owner, repo, pr
    );
    let pr: Pr = reqwest::Client::new()
        .get(&url)
        .bearer_auth(token)
        .header("Accept", "application/vnd.github+json")
        .send()
        .await?
        .error_for_status()?
        .json()
        .await?;
    Ok(pr.base.sha)
}
pub async fn fetch_pr_diff(
    token: &str,
    owner: &str,
    repo: &str,
    pr: u64,
) -> Result<String, reqwest::Error> {
    let url = format!(
        "https://api.github.com/repos/{}/{}/pulls/{}",
        owner, repo, pr
    );
    let text = reqwest::Client::new()
        .get(&url)
        .bearer_auth(token)
        .header("Accept", "application/vnd.github.v3.diff")
        .send()
        .await?
        .error_for_status()?
        .text()
        .await?;
    Ok(text)
}

pub async fn create_check_run(
    token: &str,
    owner: &str,
    repo: &str,
    sha: &str,
    title: &str,
    summary: &str,
    annotations: &[(&str, i64, &str)],
) -> Result<i64, String> {
    create_check_run_at("https://api.github.com", token, owner, repo, sha, title, summary, annotations).await
}

/// Create a check run, retrying on 429/403 with backoff. Returns `Err` if the
/// check run cannot be created after retries, so callers must not treat failure
/// as success (previously returned `Ok(None)` and silently marked the job done).
pub async fn create_check_run_at(
    api_base: &str,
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
        let resp = reqwest::Client::new()
            .post(&url)
            .bearer_auth(token)
            .header("Accept", "application/vnd.github+json")
            .json(&body)
            .send()
            .await
            .map_err(|e| format!("create_check_run: request failed: {e}"))?;
        if resp.status().is_success() {
            let v: serde_json::Value = resp.json().await.unwrap_or_default();
            if let Some(id) = v.get("id").and_then(|x| x.as_i64()) {
                return Ok(id);
            }
            return Err("create_check_run: 2xx response missing id".to_string());
        }
        let status = resp.status().as_u16();
        if status == 429 || status == 403 {
            last_err = format!("create_check_run: HTTP {status} (attempt {}/{})", attempt + 1, 4);
            tokio::time::sleep(std::time::Duration::from_secs(1u64 << attempt)).await;
            continue;
        }
        let detail = resp.text().await.unwrap_or_default();
        return Err(format!("create_check_run: HTTP {status}: {detail}"));
    }
    Err(last_err)
}

pub async fn update_check_run(
    token: &str,
    owner: &str,
    repo: &str,
    run_id: i64,
    summary: &str,
) -> Result<(), reqwest::Error> {
    let url = format!(
        "https://api.github.com/repos/{}/{}/check-runs/{}",
        owner, repo, run_id
    );
    let body = serde_json::json!({ "output": { "title": "Lineage", "summary": summary } });
    reqwest::Client::new()
        .patch(&url)
        .bearer_auth(token)
        .header("Accept", "application/vnd.github+json")
        .json(&body)
        .send()
        .await?
        .error_for_status()?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{Read, Write};
    use std::net::TcpListener;
    use std::thread;

    const KEY: &str = "-----BEGIN RSA PRIVATE KEY-----\nMIIEpAIBAAKCAQEA0Z3VS5JJcds3xfn/ygWyF8PbnGy0AHB7MhgwMb5b8fFjX0zP\n...placeholder...\n-----END RSA PRIVATE KEY-----";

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
        let res = create_check_run_at(
            &api.base, "tok", "owner", "repo", "sha1", "Lineage", "sum",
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
        let res = create_check_run_at(
            &api.base, "tok", "owner", "repo", "sha1", "Lineage", "sum", &[],
        )
        .await;
        assert_eq!(res, Ok(42));
    }
}
