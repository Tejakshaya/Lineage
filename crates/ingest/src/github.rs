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

#[cfg(test)]
mod tests {
    use super::*;
    const KEY: &str = "-----BEGIN RSA PRIVATE KEY-----\nMIIEpAIBAAKCAQEA0Z3VS5JJcds3xfn/ygWyF8PbnGy0AHB7MhgwMb5b8fFjX0zP\n...placeholder...\n-----END RSA PRIVATE KEY-----";

    #[test]
    fn make_jwt_bad_key_errors() {
        assert!(make_jwt("1", "not-a-key").is_err());
    }
}
pub async fn create_check_run(
    token: &str,
    owner: &str,
    repo: &str,
    sha: &str,
    title: &str,
    summary: &str,
    annotations: &[(&str, i64, &str)],
) -> Result<Option<i64>, reqwest::Error> {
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
    let url = format!("https://api.github.com/repos/{}/{}/check-runs", owner, repo);
    for attempt in 0..4u32 {
        let resp = reqwest::Client::new()
            .post(&url)
            .bearer_auth(token)
            .header("Accept", "application/vnd.github+json")
            .json(&body)
            .send()
            .await?;
        if resp.status().is_success() {
            let v: serde_json::Value = resp.json().await.unwrap_or_default();
            return Ok(v.get("id").and_then(|x| x.as_i64()));
        }
        if resp.status().as_u16() == 429 || resp.status().as_u16() == 403 {
            tokio::time::sleep(std::time::Duration::from_secs(1u64 << attempt)).await;
            continue;
        }
        return Err(resp.error_for_status().unwrap_err());
    }
    Ok(None)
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
