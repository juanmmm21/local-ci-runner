//! Lecturas del historial para enseñarlo (`lcr status`): abrir la base de datos sin tocarla,
//! listar ejecuciones con filtros y contar cómo acabaron.

use std::path::Path;
use std::time::Duration;

use lcr_exec::JobConclusion;
use rusqlite::{Connection, OpenFlags, params};

use crate::error::QueueError;
use crate::model::{StoredRun, corrupt, parse_job_conclusion};
use crate::schema::SCHEMA_VERSION;
use crate::store::{RUN_COLUMNS, RawRun, Store};

/// Qué ejecuciones listar, de la más nueva a la más vieja.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RunQuery {
    /// `owner/name`, o solo `name` para cualquier dueño; sin distinguir mayúsculas, como GitHub.
    pub repository: Option<String>,
    /// Solo las que fallaron (también por tiempo agotado).
    pub failed_only: bool,
    pub limit: u32,
}

/// Cuántas ejecuciones hay en cola y en curso, y cómo acabaron las cerradas desde un momento.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct RunTally {
    pub queued: u64,
    pub in_progress: u64,
    /// Conclusión y número de ejecuciones, de la más a la menos frecuente.
    pub completed: Vec<(JobConclusion, u64)>,
}

impl Store {
    /// Abre una base de datos que ya existe sin escribir en ella: ni migraciones ni cambios de
    /// modo. Leer el historial no debe poder romper al demonio que lo está escribiendo, y con
    /// WAL la lectura no lo bloquea.
    pub fn open_read_only(path: &Path) -> Result<Self, QueueError> {
        let open_error = |source| QueueError::Open {
            path: path.to_owned(),
            source,
        };
        let conn = Connection::open_with_flags(
            path,
            OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
        )
        .map_err(open_error)?;
        conn.busy_timeout(Duration::from_secs(10))
            .map_err(open_error)?;
        let found: u32 = conn
            .pragma_query_value(None, "user_version", |row| row.get(0))
            .map_err(open_error)?;
        if found > SCHEMA_VERSION {
            return Err(QueueError::NewerSchema {
                path: path.to_owned(),
                found,
                supported: SCHEMA_VERSION,
            });
        }
        // Un esquema más viejo se lee igual: las migraciones solo añaden tablas, y lo que falte
        // (las semillas de los re-runs) sale como error en la lectura concreta.
        if found == 0 {
            return Err(QueueError::NotADatabase {
                path: path.to_owned(),
            });
        }
        Ok(Self::from_connection(conn))
    }

    /// Ejecuciones según `query`, de la más nueva a la más vieja.
    pub fn runs(&self, query: &RunQuery) -> Result<Vec<StoredRun>, QueueError> {
        let raw: Vec<RawRun> = self
            .conn()
            .prepare(&format!(
                "{RUN_COLUMNS}
                 WHERE (?1 IS NULL
                        OR repository = ?1 COLLATE NOCASE
                        OR (instr(?1, '/') = 0
                            AND substr(repository, instr(repository, '/') + 1) = ?1 COLLATE NOCASE))
                   AND (?2 = 0 OR conclusion IN ('failure', 'timed_out'))
                 ORDER BY id DESC LIMIT ?3"
            ))?
            .query_map(
                params![query.repository, query.failed_only, query.limit],
                RawRun::read,
            )?
            .collect::<Result<_, _>>()?;
        raw.into_iter().map(RawRun::into_run).collect()
    }

    /// Recuento de ejecuciones: las que esperan o corren ahora y las cerradas desde `since_ms`
    /// (milisegundos desde la época Unix, por la hora de creación).
    pub fn run_tally(&self, since_ms: i64) -> Result<RunTally, QueueError> {
        let mut tally = RunTally::default();
        let raw: Vec<(String, Option<String>, i64)> = self
            .conn()
            .prepare(
                "SELECT status, conclusion, count(*) FROM runs
                 WHERE status != 'completed' OR created_at >= ?1
                 GROUP BY status, conclusion
                 ORDER BY count(*) DESC, conclusion",
            )?
            .query_map([since_ms], |row| {
                Ok((row.get(0)?, row.get(1)?, row.get(2)?))
            })?
            .collect::<Result<_, _>>()?;
        for (status, conclusion, count) in raw {
            let count = u64::try_from(count).map_err(|_| corrupt("count", &count.to_string()))?;
            match (status.as_str(), conclusion) {
                ("queued", _) => tally.queued += count,
                ("in_progress", _) => tally.in_progress += count,
                (_, Some(conclusion)) => tally
                    .completed
                    .push((parse_job_conclusion(&conclusion)?, count)),
                (_, None) => return Err(corrupt("runs.conclusion", "NULL")),
            }
        }
        Ok(tally)
    }
}
