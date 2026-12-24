use correlator::ProdHit;
use serde::Deserialize;

#[derive(Deserialize)]
struct Pr { data: PrData }
#[derive(Deserialize)]
struct PrData { result: Vec<PrResult> }
#[derive(Deserialize)]
struct PrResult { metric: std::collections::HashMap<String, String>, value: (f64, String) }

pub async fn fetch_prometheus(base_url: &str, query: &str) -> Vec<ProdHit> {
    let url = format!("{}/api/v1/query?query={}", base_url.trim_end_matches('/'), urlencoding::encode(query));
    let mut out = Vec::new();
    if let Ok(resp) = reqwest::get(&url).await {
        if let Ok(pr) = resp.json::<Pr>().await {
            for r in pr.data.result {
                let file = r.metric.get("file").cloned().unwrap_or_default();
                let line: usize = r.metric.get("line").and_then(|s| s.parse().ok()).unwrap_or(0);
                let rate: f64 = r.value.1.parse().unwrap_or(0.0);
                out.push(ProdHit { file, line, endpoints: vec![], req_per_min: rate, err_rate: 0.0 });
            }
        }
    }
    out
}
