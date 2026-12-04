use lcr_exec::{
    Annotation, AnnotationLevel, JobEvent, JobResult, LogEntry, OutputLine, OutputStream,
    StepResult,
};
use rusqlite::{Connection, params};

use crate::error::QueueError;
use crate::model::{JobId, StepId, corrupt, phase_str};
use crate::store::{Store, now_ms};

/// Guarda en directo lo que va pasando en un job: cada línea del log se escribe al llegar, así
/// que si `lcr` se cae a medias lo que ya salió sigue ahí. Lo da [`Store::start_job`].
#[derive(Debug)]
pub struct JobRecorder<'s> {
    store: &'s Store,
    job: JobId,
    /// Paso que ha empezado y aún no ha terminado. Los pasos de un job van de uno en uno.
    open_step: Option<StepId>,
    next_ordinal: u32,
    next_seq: u64,
}

impl<'s> JobRecorder<'s> {
    pub(crate) fn new(store: &'s Store, job: JobId, next_seq: u64) -> Self {
        Self {
            store,
            job,
            open_step: None,
            next_ordinal: 0,
            next_seq,
        }
    }

    pub fn job(&self) -> JobId {
        self.job
    }

    /// Guarda un evento de `run_job`.
    pub fn record(&mut self, event: &JobEvent<'_>) -> Result<(), QueueError> {
        match *event {
            JobEvent::StepStarted { index, name } => {
                let id = self.insert_step(index, name)?;
                self.open_step = Some(id);
            }
            JobEvent::StepLog { index, entry } => {
                // Un paso que escribe antes de anunciarse (los que se saltan con su motivo)
                // abre su fila aquí; el nombre llega con el final del paso.
                let step = match self.open_step {
                    Some(step) => step,
                    None => {
                        let id = self.insert_step(index, "")?;
                        self.open_step = Some(id);
                        id
                    }
                };
                self.append(Some(step), entry)?;
            }
            JobEvent::StepFinished(result) => {
                let step = match self.open_step.take() {
                    Some(step) => step,
                    None => self.insert_step(result.index, &result.name)?,
                };
                self.complete_step(step, result)?;
            }
            JobEvent::JobLog(entry) => self.append(None, entry)?,
        }
        Ok(())
    }

    /// Cierra el job con su resultado ([`Store::finish_job`]).
    pub fn finish(self, result: &JobResult) -> Result<(), QueueError> {
        self.store.finish_job(self.job, result)
    }

    fn insert_step(&mut self, index: usize, name: &str) -> Result<StepId, QueueError> {
        let conn = self.store.conn();
        conn.execute(
            "INSERT INTO steps (job_id, ordinal, step_index, name, status, started_at)
             VALUES (?1, ?2, ?3, ?4, 'in_progress', ?5)",
            params![
                self.job.0,
                self.next_ordinal,
                i64::try_from(index).unwrap_or(i64::MAX),
                name,
                now_ms()
            ],
        )?;
        self.next_ordinal += 1;
        Ok(StepId(conn.last_insert_rowid()))
    }

    fn complete_step(&self, step: StepId, result: &StepResult) -> Result<(), QueueError> {
        self.store.conn().execute(
            "UPDATE steps SET phase = ?2, name = ?3, status = 'completed', outcome = ?4,
                              conclusion = ?5, exit_code = ?6, summary = ?7, unsupported = ?8,
                              completed_at = ?9
             WHERE id = ?1",
            params![
                step.0,
                phase_str(result.phase),
                result.name,
                result.outcome.as_str(),
                result.conclusion.as_str(),
                result.exit_code,
                result.summary,
                result.unsupported,
                now_ms(),
            ],
        )?;
        Ok(())
    }

    fn append(&mut self, step: Option<StepId>, entry: &LogEntry) -> Result<(), QueueError> {
        insert_line(self.store.conn(), self.job, self.next_seq, step, entry)?;
        self.next_seq += 1;
        Ok(())
    }
}

/// Siguiente número de línea libre en el log de un job.
pub(crate) fn next_seq(conn: &Connection, job: JobId) -> Result<u64, QueueError> {
    let next: i64 = conn.query_row(
        "SELECT COALESCE(MAX(seq) + 1, 0) FROM log_lines WHERE job_id = ?1",
        [job.0],
        |row| row.get(0),
    )?;
    u64::try_from(next).map_err(|_| corrupt("log_lines.seq", &next.to_string()))
}

pub(crate) fn insert_line(
    conn: &Connection,
    job: JobId,
    seq: u64,
    step: Option<StepId>,
    entry: &LogEntry,
) -> Result<(), QueueError> {
    let empty = Annotation::runner(AnnotationLevel::Notice, String::new());
    let (kind, text, annotation) = match entry {
        LogEntry::Output(OutputLine {
            stream: OutputStream::Stdout,
            text,
        }) => ("stdout", text.as_str(), None),
        LogEntry::Output(OutputLine {
            stream: OutputStream::Stderr,
            text,
        }) => ("stderr", text.as_str(), None),
        LogEntry::GroupStart(title) => ("group_start", title.as_str(), None),
        LogEntry::GroupEnd => ("group_end", "", None),
        LogEntry::Annotation(annotation) => {
            ("annotation", annotation.message.as_str(), Some(annotation))
        }
        LogEntry::Debug(text) => ("debug", text.as_str(), None),
        LogEntry::Runner(text) => ("runner", text.as_str(), None),
    };
    let position = annotation.unwrap_or(&empty);
    conn.execute(
        "INSERT INTO log_lines (job_id, seq, step_id, kind, text, level, title, file, line,
                                end_line, col, end_col)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12)",
        params![
            job.0,
            i64::try_from(seq).unwrap_or(i64::MAX),
            step.map(|step| step.0),
            kind,
            text,
            annotation.map(|annotation| annotation.level.as_str()),
            position.title,
            position.file,
            position.line,
            position.end_line,
            position.column,
            position.end_column,
        ],
    )?;
    Ok(())
}

/// Rehace un [`LogEntry`] a partir de sus columnas; `position` es `line`, `end_line`, `col` y
/// `end_col`.
pub(crate) fn entry_from_columns(
    kind: &str,
    text: String,
    level: Option<&str>,
    title: Option<String>,
    file: Option<String>,
    position: [Option<u32>; 4],
) -> Result<LogEntry, QueueError> {
    Ok(match kind {
        "stdout" | "stderr" => LogEntry::Output(OutputLine {
            stream: if kind == "stdout" {
                OutputStream::Stdout
            } else {
                OutputStream::Stderr
            },
            text,
        }),
        "group_start" => LogEntry::GroupStart(text),
        "group_end" => LogEntry::GroupEnd,
        "debug" => LogEntry::Debug(text),
        "runner" => LogEntry::Runner(text),
        "annotation" => {
            let level = match level {
                Some("error") => AnnotationLevel::Error,
                Some("warning") => AnnotationLevel::Warning,
                Some("notice") => AnnotationLevel::Notice,
                other => return Err(corrupt("log_lines.level", other.unwrap_or("NULL"))),
            };
            let [line, end_line, column, end_column] = position;
            LogEntry::Annotation(Annotation {
                level,
                message: text,
                title,
                file,
                line,
                end_line,
                column,
                end_column,
            })
        }
        other => return Err(corrupt("log_lines.kind", other)),
    })
}
