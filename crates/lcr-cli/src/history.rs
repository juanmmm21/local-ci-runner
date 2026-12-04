//! Historial de `lcr run` en la base de datos de estado (`lcr-queue`): la ejecución, sus jobs,
//! sus pasos y su log, guardados según pasan.
//!
//! El historial no debe impedir correr un job: si la base de datos falla, `lcr run` sigue sin
//! él y lo dice.

use std::path::{Path, PathBuf};

use lcr_exec::{JobConclusion, JobEvent, JobResult, LogEntry};
use lcr_queue::{JobId, JobRecorder, NewJob, NewRun, QueueError, RunId, Store, default_path};

pub struct History {
    store: Store,
    path: PathBuf,
    run: RunId,
    jobs: Vec<JobId>,
}

impl History {
    /// Abre la base de datos, cierra lo que dejó a medias un `lcr` que ya no corre y apunta la
    /// ejecución con sus jobs en cola, en el mismo orden que `jobs`.
    pub fn open(path: Option<&Path>, run: &NewRun, jobs: &[NewJob]) -> Option<Self> {
        let path = match path.map(Path::to_owned).or_else(default_path) {
            Some(path) => path,
            None => {
                eprintln!(
                    "warning: no history for this run: cannot find a state directory (set HOME)"
                );
                return None;
            }
        };
        match Self::try_open(path, run, jobs) {
            Ok(history) => Some(history),
            Err(error) => {
                eprintln!("warning: no history for this run: {error}");
                None
            }
        }
    }

    fn try_open(path: PathBuf, run: &NewRun, jobs: &[NewJob]) -> Result<Self, QueueError> {
        let store = Store::open(&path)?;
        let recovery = store.recover_interrupted()?;
        let interrupted = recovery.interrupted_jobs.len();
        if interrupted > 0 {
            println!(
                "marked {interrupted} job(s) as failed: an earlier lcr stopped while running them"
            );
        }
        let id = store.create_run(run)?;
        let jobs = jobs
            .iter()
            .map(|job| store.add_job(id, job))
            .collect::<Result<_, _>>()?;
        Ok(Self {
            store,
            path,
            run: id,
            jobs,
        })
    }

    /// Pasa el job `index` a «en curso» y da con qué ir guardando sus eventos.
    pub fn start(&self, index: usize) -> Option<LiveJob<'_>> {
        let job = *self.jobs.get(index)?;
        match self.store.start_job(job) {
            Ok(recorder) => Some(LiveJob {
                recorder: Some(recorder),
            }),
            Err(error) => {
                eprintln!("warning: the history will miss this job: {error}");
                None
            }
        }
    }

    /// Cierra el job `index` con su resultado, o como fallido con el error del runner.
    pub fn finish(
        &self,
        index: usize,
        live: Option<LiveJob<'_>>,
        result: Result<&JobResult, &str>,
    ) {
        let Some(&job) = self.jobs.get(index) else {
            return;
        };
        if live.is_none() {
            return;
        }
        let saved = match result {
            Ok(result) => self.store.finish_job(job, result),
            Err(error) => self.store.fail_job(job, error),
        };
        warn_on(saved);
    }

    /// Cierra un job que no llegó a arrancar, con el motivo en su log.
    pub fn not_started(&self, index: usize, conclusion: JobConclusion, reason: &str) {
        if let Some(&job) = self.jobs.get(index) {
            warn_on(self.store.complete_unstarted_job(
                job,
                conclusion,
                Some(&LogEntry::Runner(reason.to_owned())),
            ));
        }
    }

    /// Cierra la ejecución y dice dónde ha quedado.
    pub fn complete(self) {
        match self.store.complete_run(self.run) {
            Ok(_) => println!("history: run {} saved in {}", self.run, self.path.display()),
            Err(error) => eprintln!("warning: the history of this run is incomplete: {error}"),
        }
    }
}

/// Un job en curso del historial.
pub struct LiveJob<'s> {
    /// `None` desde que una escritura falla: se avisa una vez y el job sigue sin guardar más log.
    recorder: Option<JobRecorder<'s>>,
}

impl LiveJob<'_> {
    pub fn record(&mut self, event: &JobEvent<'_>) {
        let Some(recorder) = self.recorder.as_mut() else {
            return;
        };
        if let Err(error) = recorder.record(event) {
            eprintln!("warning: the history stops recording this job's log: {error}");
            self.recorder = None;
        }
    }
}

fn warn_on(result: Result<(), QueueError>) {
    if let Err(error) = result {
        eprintln!("warning: the history could not be updated: {error}");
    }
}
