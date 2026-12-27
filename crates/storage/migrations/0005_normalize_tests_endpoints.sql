CREATE TABLE IF NOT EXISTS line_tests (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    sha TEXT NOT NULL,
    file TEXT NOT NULL,
    line INTEGER NOT NULL,
    test_name TEXT NOT NULL,
    UNIQUE(sha, file, line, test_name)
);
CREATE INDEX IF NOT EXISTS idx_line_tests_lookup ON line_tests(sha, file, line);

CREATE TABLE IF NOT EXISTS line_endpoints (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    sha TEXT NOT NULL,
    file TEXT NOT NULL,
    line INTEGER NOT NULL,
    endpoint TEXT NOT NULL,
    UNIQUE(sha, file, line, endpoint)
);
CREATE INDEX IF NOT EXISTS idx_line_endpoints_lookup ON line_endpoints(sha, file, line);
