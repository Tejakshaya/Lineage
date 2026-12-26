-- One row per (sha, file, line). Deduplicate any pre-existing duplicates first
-- (keep the lowest id per key) so the unique index can be created safely.
DELETE FROM lines
WHERE id NOT IN (
  SELECT MIN(id) FROM lines GROUP BY sha, file, line
);

CREATE UNIQUE INDEX IF NOT EXISTS idx_lines_sha_file_line
  ON lines (sha, file, line);
