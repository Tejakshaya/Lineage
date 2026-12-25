pub async fn create_check_run(token: &str, owner: &str, repo: &str, sha: &str, title: &str, summary: &str, annotations: &[(&str, i64, &str)]) -> Result<Option<i64>, reqwest::Error> {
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
        let resp = reqwest::Client::new().post(&url).bearer_auth(token).header("Accept", "application/vnd.github+json").json(&body).send().await?;
        if resp.status().is_success() {
            let v: serde_json::Value = resp.json().await.unwrap_or_default();
            return Ok(v.get("id").and_then(|x| x.as_i64()));
        }
        if resp.status().as_u16() == 429 || resp.status().as_u16() == 403 {
            tokio::time::sleep(std::time::Duration::from_secs(1u64 << attempt)).await;
            continue;
        }
        return Ok(None);
    }
    Ok(None)
}
