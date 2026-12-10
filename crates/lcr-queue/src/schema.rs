use std::path::Path;

use rusqlite::Connection;

use crate::error::QueueError;

/// Migraciones en orden. La versión del esquema es cuántas hay aplicadas y se guarda en
/// `PRAGMA user_version`: una migración nueva va siempre al final, nunca se edita una vieja
/// (habría bases de datos que ya la tienen aplicada).
const MIGRATIONS: &[&str] = &[
    r#"
CREATE TABLE runs (
    id INTEGER PRIMARY KEY,
    repository TEXT NOT NULL,
    workflow_path TEXT NOT NULL,
    workflow_name TEXT NOT NULL,
    event TEXT NOT NULL,
    git_ref TEXT NOT NULL,
    sha TEXT NOT NULL,
    status TEXT NOT NULL CHECK (status IN ('queued', 'in_progress', 'completed')),
    conclusion TEXT CHECK (conclusion IN ('success', 'failure', 'cancelled', 'timed_out', 'skipped')),
    owner_pid INTEGER,
    created_at INTEGER NOT NULL,
    started_at INTEGER,
    completed_at INTEGER
);
CREATE INDEX runs_status ON runs (status);

CREATE TABLE jobs (
    id INTEGER PRIMARY KEY,
    run_id INTEGER NOT NULL REFERENCES runs (id) ON DELETE CASCADE,
    job_key TEXT NOT NULL,
    name TEXT NOT NULL,
    runs_on TEXT NOT NULL,
    status TEXT NOT NULL CHECK (status IN ('queued', 'in_progress', 'completed')),
    conclusion TEXT CHECK (conclusion IN ('success', 'failure', 'cancelled', 'timed_out', 'skipped')),
    continue_on_error INTEGER NOT NULL DEFAULT 0,
    interrupted INTEGER NOT NULL DEFAULT 0,
    owner_pid INTEGER,
    created_at INTEGER NOT NULL,
    started_at INTEGER,
    completed_at INTEGER
);
CREATE INDEX jobs_run ON jobs (run_id);
CREATE INDEX jobs_status ON jobs (status);

CREATE TABLE steps (
    id INTEGER PRIMARY KEY,
    job_id INTEGER NOT NULL REFERENCES jobs (id) ON DELETE CASCADE,
    ordinal INTEGER NOT NULL,
    step_index INTEGER NOT NULL,
    phase TEXT CHECK (phase IN ('pre', 'main', 'post')),
    name TEXT NOT NULL,
    status TEXT NOT NULL CHECK (status IN ('in_progress', 'completed')),
    outcome TEXT CHECK (outcome IN ('success', 'failure', 'cancelled', 'skipped')),
    conclusion TEXT CHECK (conclusion IN ('success', 'failure', 'cancelled', 'skipped')),
    exit_code INTEGER,
    summary TEXT,
    unsupported TEXT,
    started_at INTEGER NOT NULL,
    completed_at INTEGER,
    UNIQUE (job_id, ordinal)
);

CREATE TABLE log_lines (
    job_id INTEGER NOT NULL REFERENCES jobs (id) ON DELETE CASCADE,
    seq INTEGER NOT NULL,
    step_id INTEGER REFERENCES steps (id) ON DELETE CASCADE,
    kind TEXT NOT NULL CHECK (
        kind IN ('stdout', 'stderr', 'group_start', 'group_end', 'annotation', 'debug', 'runner')
    ),
    text TEXT NOT NULL,
    level TEXT CHECK (level IN ('error', 'warning', 'notice')),
    title TEXT,
    file TEXT,
    line INTEGER,
    end_line INTEGER,
    col INTEGER,
    end_col INTEGER,
    PRIMARY KEY (job_id, seq)
) WITHOUT ROWID;
CREATE INDEX log_lines_step ON log_lines (step_id);
"#,
    r#"
CREATE TABLE concurrency_slots (
    id INTEGER PRIMARY KEY,
    repository TEXT NOT NULL,
    group_key TEXT NOT NULL,
    group_name TEXT NOT NULL,
    run_id INTEGER UNIQUE REFERENCES runs (id) ON DELETE CASCADE,
    job_id INTEGER UNIQUE REFERENCES jobs (id) ON DELETE CASCADE,
    state TEXT NOT NULL CHECK (state IN ('running', 'pending')),
    claimed_at INTEGER NOT NULL,
    CHECK ((run_id IS NULL) != (job_id IS NULL))
);
CREATE UNIQUE INDEX concurrency_slots_running
    ON concurrency_slots (repository, group_key) WHERE state = 'running';
CREATE INDEX concurrency_slots_group ON concurrency_slots (repository, group_key, id);
"#,
    r#"
CREATE TABLE poll_snapshots (
    repository TEXT PRIMARY KEY,
    snapshot TEXT NOT NULL,
    saved_at INTEGER NOT NULL
);
"#,
    r#"
CREATE TABLE run_seeds (
    run_id INTEGER PRIMARY KEY REFERENCES runs (id) ON DELETE CASCADE,
    seed TEXT NOT NULL
);
"#,
    r#"
CREATE TABLE schedule_marks (
    repository TEXT NOT NULL,
    workflow_path TEXT NOT NULL,
    cron TEXT NOT NULL,
    checked_until INTEGER NOT NULL,
    PRIMARY KEY (repository, workflow_path, cron)
) WITHOUT ROWID;
"#,
];

/// Versión del esquema que entiende este `lcr`.
pub const SCHEMA_VERSION: u32 = MIGRATIONS.len() as u32;

/// Lleva la base de datos a [`SCHEMA_VERSION`]. Cada migración va en su transacción junto con
/// el cambio de versión, así que un corte a medias no deja un esquema a medio aplicar.
pub(crate) fn migrate(conn: &mut Connection, path: &Path) -> Result<(), QueueError> {
    let found: u32 = conn.pragma_query_value(None, "user_version", |row| row.get(0))?;
    if found > SCHEMA_VERSION {
        return Err(QueueError::NewerSchema {
            path: path.to_owned(),
            found,
            supported: SCHEMA_VERSION,
        });
    }
    for (index, migration) in MIGRATIONS.iter().enumerate().skip(found as usize) {
        let tx = conn.transaction()?;
        tx.execute_batch(migration)?;
        tx.pragma_update(None, "user_version", index as u32 + 1)?;
        tx.commit()?;
    }
    Ok(())
}
