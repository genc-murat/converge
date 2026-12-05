-- Converge schema, DESIGN §11.1 (v1.3.26), verbatim: the eight tables of §11.1.
-- Schema changes are new migration files (§11.3); this one is never edited.

CREATE TABLE tasks (
    id TEXT PRIMARY KEY,
    prompt TEXT NOT NULL,
    task_type TEXT NOT NULL,
    strategy TEXT NOT NULL,
    consensus_mode TEXT NOT NULL,
    budget TEXT,                        -- JSON (BudgetOverrides); NULL = TOML [budget]
    constraints TEXT NOT NULL,          -- JSON array
    expected_output TEXT,
    created_at TEXT NOT NULL
);

CREATE TABLE runs (
    id TEXT PRIMARY KEY,
    task_id TEXT NOT NULL REFERENCES tasks(id),
    status TEXT NOT NULL,
    current_round INTEGER NOT NULL DEFAULT 1,   -- tur sonu checkpoint; resume bunu okur
    strategy TEXT NOT NULL,
    consensus_mode TEXT NOT NULL,
    profile_snapshot TEXT NOT NULL,
    config_snapshot TEXT NOT NULL,
    prompt_template_version TEXT NOT NULL,
    prompt_template_snapshot TEXT NOT NULL,
    rubric_snapshot TEXT NOT NULL,
    seed INTEGER NOT NULL,
    temperature REAL NOT NULL,
    config_hash TEXT NOT NULL,
    code_version TEXT NOT NULL,             -- replay önkoşulu (§11.5 kural 4); binary sürümü (örn. Cargo paket sürümü)
    started_at TEXT NOT NULL,
    ended_at TEXT,
    termination TEXT,
    error TEXT
);

CREATE TABLE candidates (
    id TEXT PRIMARY KEY,
    run_id TEXT NOT NULL REFERENCES runs(id),
    round INTEGER NOT NULL,
    model_id TEXT NOT NULL,
    parent_id TEXT REFERENCES candidates(id),
    kind TEXT NOT NULL,
    content TEXT NOT NULL,
    truncated INTEGER NOT NULL,
    finish_reason TEXT NOT NULL,
    validation TEXT,                    -- JSON (ValidationStatus); NULL = henüz çalışmadı
    input_tokens INTEGER,
    output_tokens INTEGER,
    latency_ms INTEGER NOT NULL,
    created_at TEXT NOT NULL
);

CREATE TABLE review_sessions (
    id TEXT PRIMARY KEY,
    run_id TEXT NOT NULL REFERENCES runs(id),
    round INTEGER NOT NULL,
    reviewer_id TEXT NOT NULL,
    visible_candidates TEXT NOT NULL,
    ranking TEXT NOT NULL,
    confidence REAL NOT NULL,
    created_at TEXT NOT NULL
);

CREATE TABLE evaluations (
    id TEXT PRIMARY KEY,
    run_id TEXT NOT NULL REFERENCES runs(id),
    round INTEGER NOT NULL,
    candidate_id TEXT NOT NULL REFERENCES candidates(id),
    reviewer_id TEXT NOT NULL,
    correctness INTEGER NOT NULL,
    completeness INTEGER NOT NULL,
    reasoning INTEGER NOT NULL,
    practicality INTEGER NOT NULL,
    weighted_score REAL NOT NULL,
    confidence REAL NOT NULL,
    UNIQUE(run_id, round, candidate_id, reviewer_id)
);

CREATE TABLE run_events (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    run_id TEXT NOT NULL REFERENCES runs(id),
    round INTEGER,
    kind TEXT NOT NULL,
    payload TEXT NOT NULL,
    created_at TEXT NOT NULL
);

CREATE TABLE llm_requests (
    id TEXT PRIMARY KEY,
    run_id TEXT NOT NULL REFERENCES runs(id),
    phase TEXT NOT NULL,               -- generation | review | revision | synthesis | format_repair
    job TEXT NOT NULL,                 -- round | judge: a hakemin ve sentez hakeminin satiri ayirir (§8.3)
    round INTEGER NOT NULL,               -- isteğin yapıldığı tur (sentezde durma kararının turu)
    model_id TEXT NOT NULL,               -- isteği yapan model (sentezde sentezleyici; §8.1 id→model_name)
    candidate_id TEXT,
    reviewer_id TEXT,
    idempotency_key TEXT NOT NULL,
    request_json TEXT NOT NULL,
    response_json TEXT,
    input_tokens INTEGER,
    output_tokens INTEGER,
    latency_ms INTEGER,
    status TEXT NOT NULL,
    created_at TEXT NOT NULL,
    UNIQUE(run_id, idempotency_key)
);

CREATE TABLE results (
    run_id TEXT PRIMARY KEY REFERENCES runs(id),
    answer TEXT NOT NULL,
    final_candidate_id TEXT NOT NULL,
    final_source TEXT NOT NULL,
    confidence_band TEXT NOT NULL,
    confidence_signal REAL NOT NULL,
    consensus_score REAL NOT NULL,
    quality_score REAL NOT NULL,
    rater_agreement REAL NOT NULL,
    answer_agreement REAL NOT NULL,
    selected_candidates TEXT NOT NULL,  -- JSON array (S, C1, C2 veya [final])
    unresolved_issues TEXT NOT NULL,    -- JSON array
    rounds INTEGER NOT NULL,
    termination TEXT NOT NULL,
    flags TEXT NOT NULL,                -- JSON array
    validation TEXT NOT NULL,           -- JSON
    created_at TEXT NOT NULL
);
