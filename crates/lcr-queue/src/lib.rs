//! Estado persistente de `local-ci-runner`: ejecuciones, jobs, pasos y logs en SQLite, y el
//! planificador que decide qué jobs de una ejecución corren y cuándo ([`Scheduler`]), y los
//! grupos de `concurrency` que comparten ejecuciones distintas ([`Store::claim_group`]).
//!
//! La base de datos sobrevive a reinicios: un `lcr` que arranca llama a
//! [`Store::recover_interrupted`] y los jobs que se quedaron «en curso» con su proceso ya muerto
//! se cierran como fallidos por interrupción. Los secretos nunca llegan aquí: el log que se
//! guarda es el que ya viene enmascarado de `lcr-exec`.

mod error;
mod groups;
mod listing;
mod model;
mod recorder;
mod schedule_marks;
mod scheduler;
mod schema;
mod seeds;
mod snapshots;
mod store;

pub use error::QueueError;
pub use groups::{Admission, Claim, GroupHolder, GroupSlot};
pub use listing::{RunQuery, RunTally};
pub use model::{
    JobId, NewJob, NewRun, Recovery, RunId, Status, StepId, StoredJob, StoredLogLine, StoredRun,
    StoredStep, conclude_run,
};
pub use recorder::JobRecorder;
pub use schedule_marks::ScheduleMark;
pub use scheduler::{Decision, Limits, ScheduleError, Scheduler, Unit, UnitId};
pub use schema::SCHEMA_VERSION;
pub use seeds::StoredSeed;
pub use store::{DB_FILE_NAME, Store, default_path};

#[cfg(test)]
mod groups_tests;
#[cfg(test)]
mod tests;
