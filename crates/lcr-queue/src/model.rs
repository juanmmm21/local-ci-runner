use std::fmt;

use lcr_exec::{JobConclusion, LogEntry, StepConclusion, StepPhase};

use crate::error::QueueError;
use crate::groups::GroupHolder;

macro_rules! id_type {
    ($name:ident) => {
        #[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
        pub struct $name(pub i64);

        impl fmt::Display for $name {
            fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                write!(f, "{}", self.0)
            }
        }
    };
}

id_type!(RunId);
id_type!(JobId);
id_type!(StepId);

/// Dónde está una ejecución o un job: los mismos estados que un check run de GitHub.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Status {
    Queued,
    InProgress,
    Completed,
}

impl Status {
    pub fn as_str(self) -> &'static str {
        match self {
            Status::Queued => "queued",
            Status::InProgress => "in_progress",
            Status::Completed => "completed",
        }
    }

    pub(crate) fn parse(value: &str) -> Result<Self, QueueError> {
        Ok(match value {
            "queued" => Status::Queued,
            "in_progress" => Status::InProgress,
            "completed" => Status::Completed,
            _ => return Err(corrupt("status", value)),
        })
    }
}

impl fmt::Display for Status {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

pub(crate) fn corrupt(column: &'static str, value: &str) -> QueueError {
    QueueError::Corrupt {
        column,
        value: value.to_owned(),
    }
}

pub(crate) fn parse_job_conclusion(value: &str) -> Result<JobConclusion, QueueError> {
    Ok(match value {
        "success" => JobConclusion::Success,
        "failure" => JobConclusion::Failure,
        "cancelled" => JobConclusion::Cancelled,
        "timed_out" => JobConclusion::TimedOut,
        "skipped" => JobConclusion::Skipped,
        _ => return Err(corrupt("conclusion", value)),
    })
}

pub(crate) fn parse_step_conclusion(value: &str) -> Result<StepConclusion, QueueError> {
    Ok(match value {
        "success" => StepConclusion::Success,
        "failure" => StepConclusion::Failure,
        "cancelled" => StepConclusion::Cancelled,
        "skipped" => StepConclusion::Skipped,
        _ => return Err(corrupt("steps.conclusion", value)),
    })
}

pub(crate) fn phase_str(phase: StepPhase) -> &'static str {
    match phase {
        StepPhase::Pre => "pre",
        StepPhase::Main => "main",
        StepPhase::Post => "post",
    }
}

pub(crate) fn parse_phase(value: &str) -> Result<StepPhase, QueueError> {
    Ok(match value {
        "pre" => StepPhase::Pre,
        "main" => StepPhase::Main,
        "post" => StepPhase::Post,
        _ => return Err(corrupt("steps.phase", value)),
    })
}

/// Una ejecución nueva de un workflow, antes de tener jobs.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NewRun {
    /// `owner/repo`.
    pub repository: String,
    /// Ruta del workflow dentro del repo (`.github/workflows/ci.yml`).
    pub workflow_path: String,
    pub workflow_name: String,
    pub event: String,
    pub git_ref: String,
    pub sha: String,
    /// Si la ejecución muere con este proceso (`lcr run`): cuando ya no vive, lo que quede en
    /// cola se cancela al recuperar. `false` para las del demonio, que se retoman.
    pub tied_to_process: bool,
}

/// Un job de una ejecución, ya con la matriz expandida: uno por combinación.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NewJob {
    /// Id del job en el workflow (`jobs.<id>`).
    pub job_key: String,
    /// Nombre del check en GitHub (`build (ubuntu-latest, 3.12)`).
    pub name: String,
    /// `runs-on` ya resuelto, para enseñarlo.
    pub runs_on: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StoredRun {
    pub id: RunId,
    pub repository: String,
    pub workflow_path: String,
    pub workflow_name: String,
    pub event: String,
    pub git_ref: String,
    pub sha: String,
    pub status: Status,
    pub conclusion: Option<JobConclusion>,
    /// PID del proceso al que va atada, si muere con él.
    pub owner_pid: Option<u32>,
    /// Milisegundos desde la época Unix.
    pub created_at: i64,
    pub started_at: Option<i64>,
    pub completed_at: Option<i64>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StoredJob {
    pub id: JobId,
    pub run_id: RunId,
    pub job_key: String,
    pub name: String,
    pub runs_on: String,
    pub status: Status,
    pub conclusion: Option<JobConclusion>,
    pub continue_on_error: bool,
    /// Se cerró al recuperar porque el proceso que lo corría ya no estaba.
    pub interrupted: bool,
    pub owner_pid: Option<u32>,
    pub created_at: i64,
    pub started_at: Option<i64>,
    pub completed_at: Option<i64>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StoredStep {
    pub id: StepId,
    pub job_id: JobId,
    /// Orden en el log del job (los `post` van al final aunque su paso sea de los primeros).
    pub ordinal: u32,
    /// Índice del paso en `jobs.<id>.steps`.
    pub step_index: u32,
    /// `None` mientras corre: el evento de inicio no la trae.
    pub phase: Option<StepPhase>,
    pub name: String,
    pub status: Status,
    pub outcome: Option<StepConclusion>,
    pub conclusion: Option<StepConclusion>,
    pub exit_code: Option<i64>,
    pub summary: Option<String>,
    pub unsupported: Option<String>,
    pub started_at: i64,
    pub completed_at: Option<i64>,
}

/// Una línea del log de un job, ya enmascarada. `step` es `None` en los avisos del job entero.
#[derive(Debug, Clone, PartialEq)]
pub struct StoredLogLine {
    pub seq: u64,
    pub step: Option<StepId>,
    pub entry: LogEntry,
}

/// Lo que cerró [`crate::Store::recover_interrupted`].
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Recovery {
    /// Jobs que estaban en curso con su proceso ya muerto: cerrados como fallidos.
    pub interrupted_jobs: Vec<JobId>,
    /// Jobs en cola de ejecuciones atadas a un proceso muerto: cancelados.
    pub cancelled_jobs: Vec<JobId>,
    /// Ejecuciones que se quedaron sin nada pendiente y se cerraron.
    pub completed_runs: Vec<RunId>,
    /// Los que esperaban en un grupo de `concurrency` y pasan a correr porque el que lo ocupaba
    /// terminó (o se interrumpió): hay que arrancarlos.
    pub started_in_groups: Vec<GroupHolder>,
}

impl Recovery {
    pub fn is_empty(&self) -> bool {
        self.interrupted_jobs.is_empty()
            && self.cancelled_jobs.is_empty()
            && self.completed_runs.is_empty()
            && self.started_in_groups.is_empty()
    }
}

/// Conclusión de una ejecución a partir de la de sus jobs, como la calcula GitHub: un fallo
/// (o tiempo agotado) sin `continue-on-error` la hace fallar; si no, una cancelación la
/// cancela; los saltados no cuentan, salvo que lo estén todos.
pub fn conclude_run(jobs: impl IntoIterator<Item = (JobConclusion, bool)>) -> JobConclusion {
    let mut failed = false;
    let mut cancelled = false;
    let mut ran = false;
    for (conclusion, continue_on_error) in jobs {
        match conclusion {
            JobConclusion::Failure | JobConclusion::TimedOut if !continue_on_error => {
                failed = true;
            }
            JobConclusion::Cancelled => cancelled = true,
            JobConclusion::Skipped => continue,
            _ => {}
        }
        ran = true;
    }
    if failed {
        JobConclusion::Failure
    } else if cancelled {
        JobConclusion::Cancelled
    } else if ran {
        JobConclusion::Success
    } else {
        JobConclusion::Skipped
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn run_conclusion_follows_github() {
        use JobConclusion::*;
        assert_eq!(conclude_run([(Success, false), (Skipped, false)]), Success);
        assert_eq!(conclude_run([(Success, false), (Failure, false)]), Failure);
        assert_eq!(conclude_run([(TimedOut, false)]), Failure);
        assert_eq!(conclude_run([(Failure, true), (Success, false)]), Success);
        assert_eq!(
            conclude_run([(Cancelled, false), (Success, false)]),
            Cancelled
        );
        assert_eq!(
            conclude_run([(Cancelled, false), (Failure, false)]),
            Failure
        );
        assert_eq!(conclude_run([(Skipped, false), (Skipped, false)]), Skipped);
        assert_eq!(conclude_run([]), Skipped);
    }

    #[test]
    fn values_round_trip() {
        for status in [Status::Queued, Status::InProgress, Status::Completed] {
            assert_eq!(Status::parse(status.as_str()).ok(), Some(status));
        }
        for phase in [StepPhase::Pre, StepPhase::Main, StepPhase::Post] {
            assert_eq!(parse_phase(phase_str(phase)).ok(), Some(phase));
        }
        assert!(matches!(
            Status::parse("running"),
            Err(QueueError::Corrupt {
                column: "status",
                ..
            })
        ));
    }
}
