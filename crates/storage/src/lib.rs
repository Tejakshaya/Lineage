use moka::sync::Cache;
use sqlx::SqlitePool;

pub struct Storage {
    pub pool: SqlitePool,
    pub cache: Cache<String, String>,
}

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize, PartialEq)]
pub struct LineRecord {
    pub file: String,
    pub line: i64,
    pub tests: Vec<String>,
    pub endpoints: Vec<String>,
    pub req_per_min: f64,
    pub err_rate: f64,
}

impl Storage {
    #[tracing::instrument(skip(db_url))]
    pub async fn new(db_url: &str) -> Result<Self, sqlx::Error> {
        let pool = SqlitePool::connect(db_url).await?;
        // WAL allows concurrent readers + a writer without "database is locked";
        // busy_timeout lets writers wait instead of failing immediately.
        sqlx::query("PRAGMA journal_mode=WAL")
            .execute(&pool)
            .await?;
        sqlx::query("PRAGMA busy_timeout=5000")
            .execute(&pool)
            .await?;
        sqlx::migrate!("./migrations").run(&pool).await?;
        Ok(Self {
            pool,
            cache: Cache::new(10_000),
        })
    }

    #[tracing::instrument(skip(self))]
    #[allow(clippy::too_many_arguments)]
    pub async fn insert_line(
        &self,
        sha: &str,
        file: &str,
        line: i64,
        tests: &[String],
        endpoints: &[String],
        req_per_min: f64,
        err_rate: f64,
    ) -> Result<(), sqlx::Error> {
        // Wrap the line row and its test/endpoint children in one transaction so a
        // failure mid-write cannot leave a line updated with stale (or missing)
        // children. The worker propagates errors, so the job retries instead of
        // posting a check run built from partial data.
        let mut tx = self.pool.begin().await?;
        {
            let tx = &mut *tx;
            sqlx::query(
                "INSERT INTO lines (sha, file, line, req_per_min, err_rate) VALUES (?, ?, ?, ?, ?)
                 ON CONFLICT(sha, file, line) DO UPDATE SET
                   req_per_min = COALESCE(NULLIF(excluded.req_per_min, 0.0), lines.req_per_min),
                   err_rate = COALESCE(NULLIF(excluded.err_rate, 0.0), lines.err_rate)",
            )
            .bind(sha)
            .bind(file)
            .bind(line)
            .bind(req_per_min)
            .bind(err_rate)
            .execute(&mut *tx)
            .await?;

            // Merge test names: insert new tests without deleting existing ones.
            // This prevents the worker (which may have different or empty
            // coverage) from overwriting per-test data already stored by
            // the CI Action, and vice versa.
            if !tests.is_empty() {
                for t in tests {
                    sqlx::query(
                        "INSERT OR IGNORE INTO line_tests (sha, file, line, test_name) VALUES (?, ?, ?, ?)",
                    )
                    .bind(sha)
                    .bind(file)
                    .bind(line)
                    .bind(t)
                    .execute(&mut *tx)
                    .await?;
                }
            }

            if !endpoints.is_empty() {
                for e in endpoints {
                    sqlx::query("INSERT OR IGNORE INTO line_endpoints (sha, file, line, endpoint) VALUES (?, ?, ?, ?)")
                        .bind(sha)
                        .bind(file)
                        .bind(line)
                        .bind(e)
                        .execute(&mut *tx)
                        .await?;
                }
            }
        }
        tx.commit().await?;
        self.cache.invalidate(sha);
        Ok(())
    }

    #[tracing::instrument(skip(self))]
    pub async fn prune_old_shas(&self, keep: usize) -> Result<u64, sqlx::Error> {
        // Delete lines for all but the most recent `keep` distinct SHAs.
        let rows: Vec<(String,)> = sqlx::query_as(
            "SELECT sha FROM lines GROUP BY sha ORDER BY MAX(rowid) DESC LIMIT -1 OFFSET ?",
        )
        .bind(keep as i64)
        .fetch_all(&self.pool)
        .await?;
        let mut deleted = 0u64;
        for (sha,) in &rows {
            let r = sqlx::query("DELETE FROM lines WHERE sha = ?")
                .bind(sha)
                .execute(&self.pool)
                .await?;
            sqlx::query("DELETE FROM line_tests WHERE sha = ?")
                .bind(sha)
                .execute(&self.pool)
                .await?;
            sqlx::query("DELETE FROM line_endpoints WHERE sha = ?")
                .bind(sha)
                .execute(&self.pool)
                .await?;
            deleted += r.rows_affected();
        }
        self.cache.invalidate_all();
        Ok(deleted)
    }

    #[tracing::instrument(skip(self))]
    pub async fn get_lines(&self, sha: &str) -> Result<Vec<LineRecord>, sqlx::Error> {
        if let Some(cached) = self.cache.get(sha) {
            if let Ok(rows) = serde_json::from_str::<Vec<LineRecord>>(&cached) {
                return Ok(rows);
            }
        }
        // Single query with LEFT JOIN + GROUP_CONCAT replaces the old N+1 pattern
        // (1 query for lines + 2 queries per line for tests/endpoints). A 100-line
        // diff used to issue 201 queries; now it issues 1.
        let rows = sqlx::query_as::<_, (String, i64, f64, f64, String, String)>(
            "SELECT l.file, l.line, l.req_per_min, l.err_rate,
                      COALESCE(GROUP_CONCAT(DISTINCT lt.test_name), '') as tests,
                      COALESCE(GROUP_CONCAT(DISTINCT le.endpoint), '') as endpoints
                 FROM lines l
                 LEFT JOIN line_tests lt ON lt.sha = l.sha AND lt.file = l.file AND lt.line = l.line
                 LEFT JOIN line_endpoints le ON le.sha = l.sha AND le.file = l.file AND le.line = l.line
                 WHERE l.sha = ?
                 GROUP BY l.file, l.line, l.req_per_min, l.err_rate
                 ORDER BY l.file, l.line",
        )
        .bind(sha)
        .fetch_all(&self.pool)
        .await?;

        let mut out = Vec::new();
        for (file, line, req_per_min, err_rate, tests_str, endpoints_str) in rows {
            let mut tests: Vec<String> = tests_str
                .split(',')
                .filter(|s| !s.is_empty())
                .map(|s| s.to_string())
                .collect();
            tests.sort();
            let mut endpoints: Vec<String> = endpoints_str
                .split(',')
                .filter(|s| !s.is_empty())
                .map(|s| s.to_string())
                .collect();
            endpoints.sort();
            out.push(LineRecord {
                file,
                line,
                tests,
                endpoints,
                req_per_min,
                err_rate,
            });
        }
        self.cache.insert(
            sha.to_string(),
            serde_json::to_string(&out).unwrap_or_default(),
        );
        Ok(out)
    }

    #[tracing::instrument(skip(self))]
    pub async fn should_process(
        &self,
        pr_key: &str,
        sha: &str,
        base_sha: &str,
    ) -> Result<bool, sqlx::Error> {
        let result = sqlx::query(
            "INSERT INTO debounce (pr_key, sha, base_sha) VALUES (?, ?, ?)
             ON CONFLICT(pr_key) DO UPDATE SET
               sha = excluded.sha,
               base_sha = excluded.base_sha
             WHERE debounce.sha != excluded.sha OR debounce.base_sha != excluded.base_sha",
        )
        .bind(pr_key)
        .bind(sha)
        .bind(base_sha)
        .execute(&self.pool)
        .await?;
        Ok(result.rows_affected() > 0)
    }
    pub async fn get_check_run_id(
        &self,
        name: &str,
        sha: &str,
    ) -> Result<Option<i64>, sqlx::Error> {
        let row: Option<(i64,)> = sqlx::query_as(
            "SELECT run_id FROM check_runs WHERE name = ? AND sha = ? AND run_id > 0",
        )
        .bind(name)
        .bind(sha)
        .fetch_optional(&self.pool)
        .await?;
        Ok(row.map(|r| r.0))
    }

    /// Atomically claim the right to create a check run for (name, sha).
    /// Returns true if this caller won the claim (no other caller has claimed
    /// yet), false if another caller already owns it. Uses a placeholder
    /// run_id of 0; the winner must replace it with the real run_id via
    /// save_check_run_id after creating the GitHub check run.
    pub async fn claim_check_run(&self, name: &str, sha: &str) -> Result<bool, sqlx::Error> {
        let result = sqlx::query(
            "INSERT INTO check_runs (name, sha, run_id) VALUES (?, ?, 0)
             ON CONFLICT(name, sha) DO UPDATE SET run_id = 0
             WHERE check_runs.run_id = 0",
        )
        .bind(name)
        .bind(sha)
        .execute(&self.pool)
        .await?;
        Ok(result.rows_affected() > 0)
    }

    pub async fn save_check_run_id(
        &self,
        name: &str,
        sha: &str,
        run_id: i64,
    ) -> Result<(), sqlx::Error> {
        sqlx::query("INSERT INTO check_runs (name, sha, run_id) VALUES (?, ?, ?) ON CONFLICT(name, sha) DO UPDATE SET run_id = excluded.run_id")
            .bind(name).bind(sha).bind(run_id).execute(&self.pool).await?;
        Ok(())
    }
    pub async fn enqueue_job(
        &self,
        pr_key: &str,
        sha: &str,
        base_sha: &str,
        repo: &str,
        pr_number: i64,
    ) -> Result<(), sqlx::Error> {
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_secs() as i64)
            .unwrap_or(0);
        sqlx::query(
            "INSERT INTO jobs (pr_key, sha, base_sha, repo, pr_number, status, attempts, next_run_at, created_at, error) VALUES (?, ?, ?, ?, ?, 'pending', 0, ?, ?, NULL) ON CONFLICT(pr_key, sha) DO UPDATE SET
              base_sha = excluded.base_sha,
              repo = excluded.repo,
              pr_number = excluded.pr_number,
              status = CASE WHEN jobs.status = 'dead_letter' THEN 'dead_letter' ELSE 'pending' END,
              attempts = CASE WHEN jobs.status = 'dead_letter' THEN jobs.attempts ELSE 0 END,
              next_run_at = excluded.next_run_at,
              created_at = excluded.created_at,
              error = CASE WHEN jobs.status = 'dead_letter' THEN jobs.error ELSE NULL END",
        )
        .bind(pr_key)
        .bind(sha)
        .bind(base_sha)
        .bind(repo)
        .bind(pr_number)
        .bind(now)
        .bind(now)
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    #[cfg(test)]
    fn cache_get(&self, key: &str) -> Option<String> {
        self.cache.get(key)
    }

    #[cfg(test)]
    fn cache_set(&self, key: String, val: String) {
        self.cache.insert(key, val);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::NamedTempFile;

    #[tokio::test]
    async fn insert_and_get() {
        let f = NamedTempFile::new().unwrap();
        let url = format!("sqlite://{}?mode=rwc", f.path().display());
        let s = Storage::new(&url).await.unwrap();
        s.insert_line(
            "abc",
            "a.rs",
            5,
            &["t1".to_string()],
            &["/api".to_string()],
            10.0,
            0.01,
        )
        .await
        .unwrap();
        let rows = s.get_lines("abc").await.unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].file, "a.rs");
        assert_eq!(rows[0].line, 5);
        assert!((rows[0].req_per_min - 10.0).abs() < 1e-9);
    }

    #[tokio::test]
    async fn insert_line_dedupes_same_sha_file_line() {
        // Reprocessing the same SHA (retry / re-delivery) must not create
        // duplicate rows; get_lines must not return the same line twice.
        let f = NamedTempFile::new().unwrap();
        let url = format!("sqlite://{}?mode=rwc", f.path().display());
        let s = Storage::new(&url).await.unwrap();
        s.insert_line(
            "abc",
            "a.rs",
            5,
            &["t1".to_string()],
            &["/api".to_string()],
            10.0,
            0.01,
        )
        .await
        .unwrap();
        s.insert_line(
            "abc",
            "a.rs",
            5,
            &["t1".to_string()],
            &["/api".to_string()],
            10.0,
            0.01,
        )
        .await
        .unwrap();
        s.insert_line(
            "abc",
            "a.rs",
            5,
            &["t1".to_string()],
            &["/api".to_string()],
            12.5,
            0.02,
        )
        .await
        .unwrap();
        let rows = s.get_lines("abc").await.unwrap();
        assert_eq!(rows.len(), 1, "duplicate rows for same (sha,file,line)");
        assert_eq!(rows[0].file, "a.rs");
        assert_eq!(rows[0].line, 5);
        // latest values win
        assert!(
            (rows[0].req_per_min - 12.5).abs() < 1e-9,
            "expected updated req_per_min"
        );
        assert!(
            (rows[0].err_rate - 0.02).abs() < 1e-9,
            "expected updated err_rate"
        );
    }

    #[tokio::test]
    async fn get_lines_is_deterministically_ordered() {
        let f = NamedTempFile::new().unwrap();
        let url = format!("sqlite://{}?mode=rwc", f.path().display());
        let s = Storage::new(&url).await.unwrap();
        // Insert deliberately out of order; get_lines must return sorted by (file, line).
        s.insert_line(
            "abc",
            "b.rs",
            20,
            &["t".to_string()],
            &["/p".to_string()],
            1.0,
            0.0,
        )
        .await
        .unwrap();
        s.insert_line(
            "abc",
            "a.rs",
            100,
            &["t".to_string()],
            &["/p".to_string()],
            1.0,
            0.0,
        )
        .await
        .unwrap();
        s.insert_line(
            "abc",
            "a.rs",
            5,
            &["t".to_string()],
            &["/p".to_string()],
            1.0,
            0.0,
        )
        .await
        .unwrap();
        let rows = s.get_lines("abc").await.unwrap();
        let keys: Vec<(&str, i64)> = rows.iter().map(|r| (r.file.as_str(), r.line)).collect();
        assert_eq!(
            keys,
            vec![("a.rs", 5), ("a.rs", 100), ("b.rs", 20)],
            "get_lines must return deterministic order"
        );
    }

    #[tokio::test]
    async fn insert_line_merges_test_and_endpoint_children() {
        let f = NamedTempFile::new().unwrap();
        let url = format!("sqlite://{}?mode=rwc", f.path().display());
        let s = Storage::new(&url).await.unwrap();
        s.insert_line(
            "abc",
            "a.rs",
            5,
            &["t1".to_string()],
            &["/old".to_string()],
            1.0,
            0.0,
        )
        .await
        .unwrap();
        s.insert_line(
            "abc",
            "a.rs",
            5,
            &["t2".to_string()],
            &["/new".to_string()],
            2.0,
            0.1,
        )
        .await
        .unwrap();
        let rows = s.get_lines("abc").await.unwrap();
        assert_eq!(rows.len(), 1);
        // Tests and endpoints are merged, not replaced.
        assert_eq!(rows[0].tests, vec!["t1".to_string(), "t2".to_string()]);
        assert_eq!(
            rows[0].endpoints,
            vec!["/new".to_string(), "/old".to_string()]
        );
        assert!((rows[0].req_per_min - 2.0).abs() < 1e-9);
    }

    #[tokio::test]
    async fn prune_old_shas_removes_oldest() {
        let f = NamedTempFile::new().unwrap();
        let url = format!("sqlite://{}?mode=rwc", f.path().display());
        let s = Storage::new(&url).await.unwrap();
        for sha in ["aaa", "bbb", "ccc", "ddd"] {
            s.insert_line(sha, "a.rs", 1, &["t".to_string()], &[], 1.0, 0.0)
                .await
                .unwrap();
        }
        let deleted = s.prune_old_shas(2).await.unwrap();
        assert!(deleted > 0);
        // Only 2 most recent SHAs should remain.
        let rows: Vec<(String,)> = sqlx::query_as("SELECT DISTINCT sha FROM lines")
            .fetch_all(&s.pool)
            .await
            .unwrap();
        assert_eq!(rows.len(), 2);
    }

    #[tokio::test]
    async fn cache_works() {
        let f = NamedTempFile::new().unwrap();
        let url = format!("sqlite://{}?mode=rwc", f.path().display());
        let s = Storage::new(&url).await.unwrap();
        s.cache_set("k".into(), "v".into());
        assert_eq!(s.cache_get("k"), Some("v".into()));
    }

    #[tokio::test]
    async fn debounce_idempotent() {
        let f = NamedTempFile::new().unwrap();
        let url = format!("sqlite://{}?mode=rwc", f.path().display());
        let s = Storage::new(&url).await.unwrap();
        assert!(s.should_process("k", "abc", "base1").await.unwrap());
        assert!(!s.should_process("k", "abc", "base1").await.unwrap());
        assert!(s.should_process("k", "def", "base1").await.unwrap());
        assert!(s.should_process("k", "abc", "base2").await.unwrap());
    }

    #[tokio::test]
    async fn check_run_idempotent() {
        let f = NamedTempFile::new().unwrap();
        let url = format!("sqlite://{}?mode=rwc", f.path().display());
        let s = Storage::new(&url).await.unwrap();
        assert_eq!(s.get_check_run_id("Lineage", "abc").await.unwrap(), None);
        s.save_check_run_id("Lineage", "abc", 42).await.unwrap();
        assert_eq!(
            s.get_check_run_id("Lineage", "abc").await.unwrap(),
            Some(42)
        );
    }

    #[tokio::test]
    async fn check_run_reclaim_after_failed_create() {
        // A failed create_check_run leaves run_id=0; a retry must be able to
        // reclaim the claim instead of permanently losing the check run.
        let f = NamedTempFile::new().unwrap();
        let url = format!("sqlite://{}?mode=rwc", f.path().display());
        let s = Storage::new(&url).await.unwrap();

        assert!(s.claim_check_run("Lineage", "abc").await.unwrap());
        // Simulate create_check_run failing: run_id stays 0.
        assert_eq!(s.get_check_run_id("Lineage", "abc").await.unwrap(), None);
        // Retry: reclaim the run_id=0 claim.
        assert!(s.claim_check_run("Lineage", "abc").await.unwrap());
        s.save_check_run_id("Lineage", "abc", 42).await.unwrap();
        assert_eq!(
            s.get_check_run_id("Lineage", "abc").await.unwrap(),
            Some(42)
        );
        // Now a real run_id exists: further claims are refused.
        assert!(!s.claim_check_run("Lineage", "abc").await.unwrap());
    }

    #[tokio::test]
    async fn get_lines_returns_all_tests_and_endpoints() {
        // Regression: get_lines must return every test and endpoint for a
        // line in a single query (no N+1), not just the first one found.
        let f = NamedTempFile::new().unwrap();
        let url = format!("sqlite://{}?mode=rwc", f.path().display());
        let s = Storage::new(&url).await.unwrap();
        s.insert_line(
            "abc",
            "a.rs",
            5,
            &["t1".to_string(), "t2".to_string()],
            &["/api".to_string(), "/web".to_string()],
            10.0,
            0.01,
        )
        .await
        .unwrap();
        let rows = s.get_lines("abc").await.unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].tests, vec!["t1".to_string(), "t2".to_string()]);
        assert_eq!(
            rows[0].endpoints,
            vec!["/api".to_string(), "/web".to_string()]
        );
    }

    #[tokio::test]
    async fn enqueue_job_preserves_dead_letter() {
        // Re-enqueueing a dead_letter job (same pr_key, sha) must NOT reset it
        // to pending, so operators can permanently mark a job as "give up".
        let f = NamedTempFile::new().unwrap();
        let url = format!("sqlite://{}?mode=rwc", f.path().display());
        let s = Storage::new(&url).await.unwrap();

        // First enqueue creates a pending job.
        s.enqueue_job("k", "abc", "base1", "owner/repo", 1)
            .await
            .unwrap();
        let status: String =
            sqlx::query_scalar("SELECT status FROM jobs WHERE pr_key='k' AND sha='abc'")
                .fetch_one(&s.pool)
                .await
                .unwrap();
        assert_eq!(status, "pending");

        // Manually mark it dead_letter (simulating worker exhaustion).
        sqlx::query(
            "UPDATE jobs SET status='dead_letter', error='boom' WHERE pr_key='k' AND sha='abc'",
        )
        .execute(&s.pool)
        .await
        .unwrap();
        let status: String =
            sqlx::query_scalar("SELECT status FROM jobs WHERE pr_key='k' AND sha='abc'")
                .fetch_one(&s.pool)
                .await
                .unwrap();
        assert_eq!(status, "dead_letter");

        // Re-enqueue should NOT reset dead_letter to pending.
        s.enqueue_job("k", "abc", "base2", "owner/repo", 1)
            .await
            .unwrap();
        let status: String =
            sqlx::query_scalar("SELECT status FROM jobs WHERE pr_key='k' AND sha='abc'")
                .fetch_one(&s.pool)
                .await
                .unwrap();
        assert_eq!(status, "dead_letter");
        // base_sha is still updated even for dead_letter jobs.
        let base: String =
            sqlx::query_scalar("SELECT base_sha FROM jobs WHERE pr_key='k' AND sha='abc'")
                .fetch_one(&s.pool)
                .await
                .unwrap();
        assert_eq!(base, "base2");
    }
}
