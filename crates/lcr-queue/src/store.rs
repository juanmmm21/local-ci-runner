use std::env;
use std::fs;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use lcr_exec::{Annotation, AnnotationLevel, JobConclusion, JobResult, LogEntry};
use rusqlite::{Connection, OptionalExtension, Row, Transaction, params};

use crate::error::QueueError;
use crate::groups::settle_all;
use crate::model::{
    JobId, NewJob, NewRun, Recovery, RunId, Status, StepId, StoredJob, StoredLogLine, StoredRun,
    StoredStep, conclude_run, corrupt, parse_job_conclusion, parse_phase, parse_step_conclusion,
};
use crate::recorder::{JobRecorder, insert_line, next_seq};
use crate::schema;

pub const DB_FILE_NAME: &str = "lcr.db";

/// Dónde vive la base de datos por defecto: `$XDG_STATE_HOME/lcr/lcr.db` o
/// `~/.local/state/lcr/lcr.db`. Es estado (historial y logs), no caché: borrarla pierde datos.
pub fn default_path() -> Option<PathBuf> {
    let base = env::var_os("XDG_STATE_HOME")
        .map(PathBuf::from)
        .filter(|dir| dir.is_absolute())
        .or_else(|| {
            env::var_os("HOME")
                .map(PathBuf::from)
                .filter(|home| home.is_absolute())
                .map(|home| home.join(".local").join("state"))
        })?;
    Some(base.join("lcr").join(DB_FILE_NAME))
}

/// La base de datos de estado. Todo método toma `&self` para poder compartirla entre los jobs
/// que corren a la vez en la misma tarea; los cambios de varias filas van en transacción.
#[derive(Debug)]
pub struct Store {
    conn: Connection,
    pid: u32,
}

impl Store {
    /// Abre (o crea) la base de datos y la lleva a la última versión del esquema.
    pub fn open(path: &Path) -> Result<Self, QueueError> {
        if let Some(parent) = path.parent().filter(|dir| !dir.as_os_str().is_empty()) {
            fs::create_dir_all(parent).map_err(|source| QueueError::CreateDir {
                path: parent.to_owned(),
                source,
            })?;
        }
        let conn = Connection::open(path).map_err(|source| QueueError::Open {
            path: path.to_owned(),
            source,
        })?;
        Self::init(conn, path)
    }

    /// Base de datos en memoria, para pruebas.
    pub fn open_in_memory() -> Result<Self, QueueError> {
        let conn = Connection::open_in_memory().map_err(|source| QueueError::Open {
            path: PathBuf::from(":memory:"),
            source,
        })?;
        Self::init(conn, Path::new(":memory:"))
    }

    fn init(mut conn: Connection, path: &Path) -> Result<Self, QueueError> {
        // WAL deja leer el historial (`lcr status`) mientras otro proceso escribe logs, y con
        // `synchronous = NORMAL` un corte de luz puede perder las últimas líneas pero nunca
        // corromper la base de datos.
        let _mode: String =
            conn.pragma_update_and_check(None, "journal_mode", "WAL", |row| row.get(0))?;
        conn.pragma_update(None, "synchronous", "NORMAL")?;
        conn.pragma_update(None, "foreign_keys", true)?;
        conn.busy_timeout(Duration::from_secs(10))?;
        schema::migrate(&mut conn, path)?;
        Ok(Self::from_connection(conn))
    }

    pub(crate) fn from_connection(conn: Connection) -> Self {
        Self {
            conn,
            pid: std::process::id(),
        }
    }

    pub(crate) fn conn(&self) -> &Connection {
        &self.conn
    }

    /// Crea una ejecución en cola, aún sin jobs.
    pub fn create_run(&self, run: &NewRun) -> Result<RunId, QueueError> {
        self.conn.execute(
            "INSERT INTO runs (repository, workflow_path, workflow_name, event, git_ref, sha,
                               status, owner_pid, created_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, 'queued', ?7, ?8)",
            params![
                run.repository,
                run.workflow_path,
                run.workflow_name,
                run.event,
                run.git_ref,
                run.sha,
                run.tied_to_process.then_some(self.pid),
                now_ms(),
            ],
        )?;
        Ok(RunId(self.conn.last_insert_rowid()))
    }

    /// Añade un job en cola a una ejecución que no ha terminado.
    pub fn add_job(&self, run: RunId, job: &NewJob) -> Result<JobId, QueueError> {
        let tx = self.conn.unchecked_transaction()?;
        if run_status(&tx, run)? == Status::Completed {
            return Err(QueueError::RunCompleted {
                run,
                action: "get new jobs",
            });
        }
        tx.execute(
            "INSERT INTO jobs (run_id, job_key, name, runs_on, status, created_at)
             VALUES (?1, ?2, ?3, ?4, 'queued', ?5)",
            params![run.0, job.job_key, job.name, job.runs_on, now_ms()],
        )?;
        let id = JobId(tx.last_insert_rowid());
        tx.commit()?;
        Ok(id)
    }

    /// Pasa un job de la cola a «en curso», a nombre de este proceso, y da el
    /// [`JobRecorder`] que va guardando sus pasos y su log según llegan.
    pub fn start_job(&self, job: JobId) -> Result<JobRecorder<'_>, QueueError> {
        let tx = self.conn.unchecked_transaction()?;
        let (run, status) = job_status(&tx, job)?;
        if status != Status::Queued {
            return Err(QueueError::InvalidTransition {
                job,
                status,
                action: "start",
            });
        }
        let now = now_ms();
        tx.execute(
            "UPDATE jobs SET status = 'in_progress', started_at = ?2, owner_pid = ?3
             WHERE id = ?1",
            params![job.0, now, self.pid],
        )?;
        tx.execute(
            "UPDATE runs SET status = 'in_progress', started_at = ?2
             WHERE id = ?1 AND status = 'queued'",
            params![run.0, now],
        )?;
        let seq = next_seq(&tx, job)?;
        tx.commit()?;
        Ok(JobRecorder::new(self, job, seq))
    }

    /// Cierra un job que estaba en curso con su resultado. Un paso que siguiera abierto (el
    /// job se cortó en medio) se da por cancelado.
    pub fn finish_job(&self, job: JobId, result: &JobResult) -> Result<(), QueueError> {
        let tx = self.conn.unchecked_transaction()?;
        let (_, status) = job_status(&tx, job)?;
        if status != Status::InProgress {
            return Err(QueueError::InvalidTransition {
                job,
                status,
                action: "finish",
            });
        }
        let now = now_ms();
        close_open_steps(&tx, job, now)?;
        tx.execute(
            "UPDATE jobs SET status = 'completed', conclusion = ?2, continue_on_error = ?3,
                             completed_at = ?4
             WHERE id = ?1",
            params![
                job.0,
                result.conclusion.as_str(),
                result.continue_on_error,
                now
            ],
        )?;
        tx.commit()?;
        Ok(())
    }

    /// Cierra como fallido un job en curso que no llegó a dar resultado porque falló el propio
    /// runner (Docker caído, imagen que no baja…), con el error como anotación en su log.
    pub fn fail_job(&self, job: JobId, error: &str) -> Result<(), QueueError> {
        let tx = self.conn.unchecked_transaction()?;
        let (_, status) = job_status(&tx, job)?;
        if status != Status::InProgress {
            return Err(QueueError::InvalidTransition {
                job,
                status,
                action: "fail",
            });
        }
        let now = now_ms();
        close_open_steps(&tx, job, now)?;
        let entry = LogEntry::Annotation(Annotation::runner(AnnotationLevel::Error, error));
        insert_line(&tx, job, next_seq(&tx, job)?, None, &entry)?;
        tx.execute(
            "UPDATE jobs SET status = 'completed', conclusion = 'failure', completed_at = ?2
             WHERE id = ?1",
            params![job.0, now],
        )?;
        tx.commit()?;
        Ok(())
    }

    /// Cierra un job que no llegó a arrancar (su `if:` dio falso, un `needs` falló, su
    /// `runs-on` no está soportado…), con el motivo en su log si lo hay.
    pub fn complete_unstarted_job(
        &self,
        job: JobId,
        conclusion: JobConclusion,
        reason: Option<&LogEntry>,
    ) -> Result<(), QueueError> {
        let tx = self.conn.unchecked_transaction()?;
        let (_, status) = job_status(&tx, job)?;
        if status != Status::Queued {
            return Err(QueueError::InvalidTransition {
                job,
                status,
                action: "complete without running",
            });
        }
        if let Some(entry) = reason {
            let seq = next_seq(&tx, job)?;
            insert_line(&tx, job, seq, None, entry)?;
        }
        tx.execute(
            "UPDATE jobs SET status = 'completed', conclusion = ?2, completed_at = ?3
             WHERE id = ?1",
            params![job.0, conclusion.as_str(), now_ms()],
        )?;
        tx.commit()?;
        Ok(())
    }

    /// Cierra una ejecución cuyos jobs ya terminaron todos, con la conclusión que les daría
    /// GitHub ([`conclude_run`]).
    pub fn complete_run(&self, run: RunId) -> Result<JobConclusion, QueueError> {
        let tx = self.conn.unchecked_transaction()?;
        if run_status(&tx, run)? == Status::Completed {
            return Err(QueueError::RunCompleted {
                run,
                action: "be completed again",
            });
        }
        let pending: i64 = tx.query_row(
            "SELECT COUNT(*) FROM jobs WHERE run_id = ?1 AND status != 'completed'",
            [run.0],
            |row| row.get(0),
        )?;
        if pending > 0 {
            return Err(QueueError::RunPending {
                run,
                pending: u64::try_from(pending).unwrap_or(0),
            });
        }
        let conclusion = complete_run_in(&tx, run, now_ms())?;
        tx.commit()?;
        Ok(conclusion)
    }

    /// Cierra lo que dejó a medias un `lcr` que ya no corre: los jobs en curso cuyo proceso
    /// murió se dan por fallidos (interrumpidos), los que esperaban en ejecuciones atadas a ese
    /// proceso se cancelan, y las ejecuciones que se quedan sin nada pendiente se cierran.
    /// Después, los grupos de `concurrency` sueltan a los que terminaron y dan el turno al
    /// siguiente que esperaba ([`Recovery::started_in_groups`]).
    /// Las ejecuciones sin proceso dueño (las del demonio) conservan su cola para retomarla.
    pub fn recover_interrupted(&self) -> Result<Recovery, QueueError> {
        self.recover_with(process_alive)
    }

    pub(crate) fn recover_with(&self, alive: impl Fn(u32) -> bool) -> Result<Recovery, QueueError> {
        let tx = self.conn.unchecked_transaction()?;
        let now = now_ms();
        let mut recovery = Recovery::default();
        let gone = |pid: Option<u32>| pid.is_none_or(|pid| !alive(pid));

        for (job, pid) in owned_ids(
            &tx,
            "SELECT id, owner_pid FROM jobs WHERE status = 'in_progress' ORDER BY id",
        )? {
            if !gone(pid) {
                continue;
            }
            let job = JobId(job);
            close_open_steps(&tx, job, now)?;
            let who = pid.map_or_else(|| "its process".to_owned(), |pid| format!("process {pid}"));
            let entry = LogEntry::Annotation(Annotation::runner(
                AnnotationLevel::Error,
                format!(
                    "lcr stopped while this job was running ({who} is gone); it is marked as failed"
                ),
            ));
            insert_line(&tx, job, next_seq(&tx, job)?, None, &entry)?;
            tx.execute(
                "UPDATE jobs SET status = 'completed', conclusion = 'failure', interrupted = 1,
                                 completed_at = ?2
                 WHERE id = ?1",
                params![job.0, now],
            )?;
            recovery.interrupted_jobs.push(job);
        }

        let open_runs = owned_ids(
            &tx,
            "SELECT id, owner_pid FROM runs WHERE status != 'completed' ORDER BY id",
        )?;
        for (run, pid) in open_runs {
            let run = RunId(run);
            let tied = pid.is_some();
            if tied && !gone(pid) {
                continue;
            }
            if tied {
                let queued: Vec<i64> = tx
                    .prepare(
                        "SELECT id FROM jobs WHERE run_id = ?1 AND status = 'queued' ORDER BY id",
                    )?
                    .query_map([run.0], |row| row.get(0))?
                    .collect::<Result<_, _>>()?;
                for job in queued {
                    let job = JobId(job);
                    let entry = LogEntry::Runner(
                        "not run: the lcr process that owned this run is gone".to_owned(),
                    );
                    insert_line(&tx, job, next_seq(&tx, job)?, None, &entry)?;
                    tx.execute(
                        "UPDATE jobs SET status = 'completed', conclusion = 'cancelled',
                                         interrupted = 1, completed_at = ?2
                         WHERE id = ?1",
                        params![job.0, now],
                    )?;
                    recovery.cancelled_jobs.push(job);
                }
            }
            let (total, pending): (i64, i64) = tx.query_row(
                "SELECT COUNT(*), COUNT(*) FILTER (WHERE status != 'completed')
                 FROM jobs WHERE run_id = ?1",
                [run.0],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )?;
            // Una ejecución del demonio sin jobs aún se está montando: no es un resto.
            if pending == 0 && (tied || total > 0) {
                complete_run_in(&tx, run, now)?;
                recovery.completed_runs.push(run);
            }
        }
        recovery.started_in_groups = settle_all(&tx)?;
        tx.commit()?;
        Ok(recovery)
    }

    pub fn run(&self, run: RunId) -> Result<Option<StoredRun>, QueueError> {
        self.conn
            .query_row(
                &format!("{RUN_COLUMNS} WHERE id = ?1"),
                [run.0],
                RawRun::read,
            )
            .optional()?
            .map(RawRun::into_run)
            .transpose()
    }

    /// Las últimas `limit` ejecuciones, de la más nueva a la más vieja.
    pub fn recent_runs(&self, limit: u32) -> Result<Vec<StoredRun>, QueueError> {
        let raw: Vec<RawRun> = self
            .conn
            .prepare(&format!("{RUN_COLUMNS} ORDER BY id DESC LIMIT ?1"))?
            .query_map([limit], RawRun::read)?
            .collect::<Result<_, _>>()?;
        raw.into_iter().map(RawRun::into_run).collect()
    }

    pub fn job(&self, job: JobId) -> Result<Option<StoredJob>, QueueError> {
        self.conn
            .query_row(
                &format!("{JOB_COLUMNS} WHERE id = ?1"),
                [job.0],
                RawJob::read,
            )
            .optional()?
            .map(RawJob::into_job)
            .transpose()
    }

    /// Jobs de una ejecución en el orden en que se añadieron.
    pub fn jobs(&self, run: RunId) -> Result<Vec<StoredJob>, QueueError> {
        let raw: Vec<RawJob> = self
            .conn
            .prepare(&format!("{JOB_COLUMNS} WHERE run_id = ?1 ORDER BY id"))?
            .query_map([run.0], RawJob::read)?
            .collect::<Result<_, _>>()?;
        raw.into_iter().map(RawJob::into_job).collect()
    }

    /// Pasos de un job en el orden de su log.
    pub fn steps(&self, job: JobId) -> Result<Vec<StoredStep>, QueueError> {
        let raw: Vec<RawStep> = self
            .conn
            .prepare(
                "SELECT id, job_id, ordinal, step_index, phase, name, status, outcome, conclusion,
                        exit_code, summary, unsupported, started_at, completed_at
                 FROM steps WHERE job_id = ?1 ORDER BY ordinal",
            )?
            .query_map([job.0], RawStep::read)?
            .collect::<Result<_, _>>()?;
        raw.into_iter().map(RawStep::into_step).collect()
    }

    /// El log entero de un job, en orden.
    pub fn job_log(&self, job: JobId) -> Result<Vec<StoredLogLine>, QueueError> {
        let raw: Vec<RawLine> = self
            .conn
            .prepare(
                "SELECT seq, step_id, kind, text, level, title, file, line, end_line, col, end_col
                 FROM log_lines WHERE job_id = ?1 ORDER BY seq",
            )?
            .query_map([job.0], RawLine::read)?
            .collect::<Result<_, _>>()?;
        raw.into_iter().map(RawLine::into_line).collect()
    }

    #[cfg(test)]
    pub(crate) fn set_pid(&mut self, pid: u32) {
        self.pid = pid;
    }
}

pub(crate) fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |elapsed| {
            i64::try_from(elapsed.as_millis()).unwrap_or(i64::MAX)
        })
}

/// Linux: un PID vive si tiene su carpeta en `/proc` (igual que los contenedores huérfanos).
fn process_alive(pid: u32) -> bool {
    Path::new("/proc").join(pid.to_string()).exists()
}

fn run_status(tx: &Transaction<'_>, run: RunId) -> Result<Status, QueueError> {
    let status: Option<String> = tx
        .query_row("SELECT status FROM runs WHERE id = ?1", [run.0], |row| {
            row.get(0)
        })
        .optional()?;
    Status::parse(&status.ok_or(QueueError::UnknownRun(run))?)
}

fn job_status(tx: &Transaction<'_>, job: JobId) -> Result<(RunId, Status), QueueError> {
    let found: Option<(i64, String)> = tx
        .query_row(
            "SELECT run_id, status FROM jobs WHERE id = ?1",
            [job.0],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .optional()?;
    let (run, status) = found.ok_or(QueueError::UnknownJob(job))?;
    Ok((RunId(run), Status::parse(&status)?))
}

/// Filas `(id, owner_pid)` de una consulta.
fn owned_ids(tx: &Transaction<'_>, sql: &str) -> Result<Vec<(i64, Option<u32>)>, QueueError> {
    let raw: Vec<(i64, Option<i64>)> = tx
        .prepare(sql)?
        .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))?
        .collect::<Result<_, _>>()?;
    raw.into_iter()
        .map(|(id, pid)| Ok((id, pid.map(to_pid).transpose()?)))
        .collect()
}

fn close_open_steps(tx: &Transaction<'_>, job: JobId, now: i64) -> Result<(), QueueError> {
    tx.execute(
        "UPDATE steps SET status = 'completed', outcome = 'cancelled', conclusion = 'cancelled',
                          completed_at = ?2
         WHERE job_id = ?1 AND status = 'in_progress'",
        params![job.0, now],
    )?;
    Ok(())
}

/// Cierra la ejecución con una conclusión dada, sin calcularla de sus jobs.
pub(crate) fn complete_run_as(
    tx: &Transaction<'_>,
    run: RunId,
    conclusion: JobConclusion,
    now: i64,
) -> Result<(), QueueError> {
    tx.execute(
        "UPDATE runs SET status = 'completed', conclusion = ?2, completed_at = ?3 WHERE id = ?1",
        params![run.0, conclusion.as_str(), now],
    )?;
    Ok(())
}

fn complete_run_in(
    tx: &Transaction<'_>,
    run: RunId,
    now: i64,
) -> Result<JobConclusion, QueueError> {
    let raw: Vec<(Option<String>, bool)> = tx
        .prepare("SELECT conclusion, continue_on_error FROM jobs WHERE run_id = ?1")?
        .query_map([run.0], |row| Ok((row.get(0)?, row.get(1)?)))?
        .collect::<Result<_, _>>()?;
    let mut jobs = Vec::with_capacity(raw.len());
    for (conclusion, continue_on_error) in raw {
        let conclusion = conclusion.ok_or_else(|| corrupt("jobs.conclusion", "NULL"))?;
        jobs.push((parse_job_conclusion(&conclusion)?, continue_on_error));
    }
    let conclusion = conclude_run(jobs);
    complete_run_as(tx, run, conclusion, now)?;
    Ok(conclusion)
}

fn to_pid(value: i64) -> Result<u32, QueueError> {
    u32::try_from(value).map_err(|_| corrupt("owner_pid", &value.to_string()))
}

fn to_u32(column: &'static str, value: i64) -> Result<u32, QueueError> {
    u32::try_from(value).map_err(|_| corrupt(column, &value.to_string()))
}

fn optional<T>(
    value: Option<String>,
    parse: impl Fn(&str) -> Result<T, QueueError>,
) -> Result<Option<T>, QueueError> {
    value.as_deref().map(parse).transpose()
}

pub(crate) const RUN_COLUMNS: &str =
    "SELECT id, repository, workflow_path, workflow_name, event, git_ref, sha,
                                  status, conclusion, owner_pid, created_at, started_at,
                                  completed_at
                           FROM runs";

pub(crate) struct RawRun {
    id: i64,
    repository: String,
    workflow_path: String,
    workflow_name: String,
    event: String,
    git_ref: String,
    sha: String,
    status: String,
    conclusion: Option<String>,
    owner_pid: Option<i64>,
    created_at: i64,
    started_at: Option<i64>,
    completed_at: Option<i64>,
}

impl RawRun {
    pub(crate) fn read(row: &Row<'_>) -> rusqlite::Result<Self> {
        Ok(Self {
            id: row.get(0)?,
            repository: row.get(1)?,
            workflow_path: row.get(2)?,
            workflow_name: row.get(3)?,
            event: row.get(4)?,
            git_ref: row.get(5)?,
            sha: row.get(6)?,
            status: row.get(7)?,
            conclusion: row.get(8)?,
            owner_pid: row.get(9)?,
            created_at: row.get(10)?,
            started_at: row.get(11)?,
            completed_at: row.get(12)?,
        })
    }

    pub(crate) fn into_run(self) -> Result<StoredRun, QueueError> {
        Ok(StoredRun {
            id: RunId(self.id),
            repository: self.repository,
            workflow_path: self.workflow_path,
            workflow_name: self.workflow_name,
            event: self.event,
            git_ref: self.git_ref,
            sha: self.sha,
            status: Status::parse(&self.status)?,
            conclusion: optional(self.conclusion, parse_job_conclusion)?,
            owner_pid: self.owner_pid.map(to_pid).transpose()?,
            created_at: self.created_at,
            started_at: self.started_at,
            completed_at: self.completed_at,
        })
    }
}

const JOB_COLUMNS: &str = "SELECT id, run_id, job_key, name, runs_on, status, conclusion,
                                  continue_on_error, interrupted, owner_pid, created_at,
                                  started_at, completed_at
                           FROM jobs";

struct RawJob {
    id: i64,
    run_id: i64,
    job_key: String,
    name: String,
    runs_on: String,
    status: String,
    conclusion: Option<String>,
    continue_on_error: bool,
    interrupted: bool,
    owner_pid: Option<i64>,
    created_at: i64,
    started_at: Option<i64>,
    completed_at: Option<i64>,
}

impl RawJob {
    fn read(row: &Row<'_>) -> rusqlite::Result<Self> {
        Ok(Self {
            id: row.get(0)?,
            run_id: row.get(1)?,
            job_key: row.get(2)?,
            name: row.get(3)?,
            runs_on: row.get(4)?,
            status: row.get(5)?,
            conclusion: row.get(6)?,
            continue_on_error: row.get(7)?,
            interrupted: row.get(8)?,
            owner_pid: row.get(9)?,
            created_at: row.get(10)?,
            started_at: row.get(11)?,
            completed_at: row.get(12)?,
        })
    }

    fn into_job(self) -> Result<StoredJob, QueueError> {
        Ok(StoredJob {
            id: JobId(self.id),
            run_id: RunId(self.run_id),
            job_key: self.job_key,
            name: self.name,
            runs_on: self.runs_on,
            status: Status::parse(&self.status)?,
            conclusion: optional(self.conclusion, parse_job_conclusion)?,
            continue_on_error: self.continue_on_error,
            interrupted: self.interrupted,
            owner_pid: self.owner_pid.map(to_pid).transpose()?,
            created_at: self.created_at,
            started_at: self.started_at,
            completed_at: self.completed_at,
        })
    }
}

struct RawStep {
    id: i64,
    job_id: i64,
    ordinal: i64,
    step_index: i64,
    phase: Option<String>,
    name: String,
    status: String,
    outcome: Option<String>,
    conclusion: Option<String>,
    exit_code: Option<i64>,
    summary: Option<String>,
    unsupported: Option<String>,
    started_at: i64,
    completed_at: Option<i64>,
}

impl RawStep {
    fn read(row: &Row<'_>) -> rusqlite::Result<Self> {
        Ok(Self {
            id: row.get(0)?,
            job_id: row.get(1)?,
            ordinal: row.get(2)?,
            step_index: row.get(3)?,
            phase: row.get(4)?,
            name: row.get(5)?,
            status: row.get(6)?,
            outcome: row.get(7)?,
            conclusion: row.get(8)?,
            exit_code: row.get(9)?,
            summary: row.get(10)?,
            unsupported: row.get(11)?,
            started_at: row.get(12)?,
            completed_at: row.get(13)?,
        })
    }

    fn into_step(self) -> Result<StoredStep, QueueError> {
        Ok(StoredStep {
            id: StepId(self.id),
            job_id: JobId(self.job_id),
            ordinal: to_u32("steps.ordinal", self.ordinal)?,
            step_index: to_u32("steps.step_index", self.step_index)?,
            phase: optional(self.phase, parse_phase)?,
            name: self.name,
            status: Status::parse(&self.status)?,
            outcome: optional(self.outcome, parse_step_conclusion)?,
            conclusion: optional(self.conclusion, parse_step_conclusion)?,
            exit_code: self.exit_code,
            summary: self.summary,
            unsupported: self.unsupported,
            started_at: self.started_at,
            completed_at: self.completed_at,
        })
    }
}

struct RawLine {
    seq: i64,
    step_id: Option<i64>,
    kind: String,
    text: String,
    level: Option<String>,
    title: Option<String>,
    file: Option<String>,
    line: Option<i64>,
    end_line: Option<i64>,
    col: Option<i64>,
    end_col: Option<i64>,
}

impl RawLine {
    fn read(row: &Row<'_>) -> rusqlite::Result<Self> {
        Ok(Self {
            seq: row.get(0)?,
            step_id: row.get(1)?,
            kind: row.get(2)?,
            text: row.get(3)?,
            level: row.get(4)?,
            title: row.get(5)?,
            file: row.get(6)?,
            line: row.get(7)?,
            end_line: row.get(8)?,
            col: row.get(9)?,
            end_col: row.get(10)?,
        })
    }

    fn into_line(self) -> Result<StoredLogLine, QueueError> {
        let position = |column: &'static str, value: Option<i64>| {
            value.map(|value| to_u32(column, value)).transpose()
        };
        let entry = crate::recorder::entry_from_columns(
            &self.kind,
            self.text,
            self.level.as_deref(),
            self.title,
            self.file,
            [
                position("log_lines.line", self.line)?,
                position("log_lines.end_line", self.end_line)?,
                position("log_lines.col", self.col)?,
                position("log_lines.end_col", self.end_col)?,
            ],
        )?;
        Ok(StoredLogLine {
            seq: u64::try_from(self.seq)
                .map_err(|_| corrupt("log_lines.seq", &self.seq.to_string()))?,
            step: self.step_id.map(StepId),
            entry,
        })
    }
}
