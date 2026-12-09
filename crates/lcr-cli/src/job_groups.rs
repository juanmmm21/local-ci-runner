//! El `concurrency` de job entre ejecuciones del demonio (ADR 0010, ADR 0020): un job con
//! `jobs.<id>.concurrency` pide sitio en el grupo antes de arrancar y espera, se cancela o
//! cancela al que corre según lo que diga el almacén (`Store::claim_group`).
//!
//! Dentro de una ejecución ya los serializa el `Scheduler`; esto es lo que pasa cuando el grupo
//! lo comparten ejecuciones distintas. Los grupos son del repo: un job puede coincidir con el
//! grupo de workflow de otra ejecución, así que lo que toque a una ejecución entera se pasa al
//! demonio por [`RunGroupEvent`].
//!
//! Todo corre en el mismo hilo (el demonio usa un runtime de un hilo), por eso basta un
//! `RefCell` para la lista de los que esperan.

use std::cell::RefCell;
use std::collections::HashMap;

use lcr_exec::CancelHandle;
use lcr_queue::{Admission, GroupHolder, JobId, RunId, Store};
use lcr_workflow::ConcurrencyQueue;
use lcr_workflow::plan::{ResolvedConcurrency, group_key};
use tokio::sync::{mpsc, oneshot};

/// Lo que el grupo de un job le pide al demonio sobre una ejecución entera que tiene el mismo
/// grupo de workflow.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RunGroupEvent {
    /// Le ha llegado el turno: arrancarla.
    Start(RunId),
    /// Esperaba y un job más nuevo ocupa su sitio: cerrarla cancelada con `reason`.
    Displaced { run: RunId, reason: String },
    /// Corre y un job nuevo del grupo trae `cancel-in-progress`: cancelarla.
    Cancel(RunId),
}

/// Lo que le llega a un job que espera su turno en un grupo.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Turn {
    Go,
    /// Se cierra sin correr (lo sustituye otro más nuevo); el motivo va a su log y a su check.
    Cancelled(String),
}

/// Qué le toca a un job al pedir su grupo.
#[derive(Debug)]
pub enum Entry {
    /// Puede arrancar ya.
    Admitted,
    /// Otro corre en el grupo: esperar a que llegue el turno.
    Waiting(oneshot::Receiver<Turn>),
    /// No corre: `queue: max` con la fila llena (cancelado) o el grupo no se pudo apuntar
    /// (fallido).
    Refused { cancelled: bool, reason: String },
}

/// Quién pide el grupo, para apuntarlo y para contárselo a los que sustituye.
pub struct Claimant<'a> {
    pub job: JobId,
    pub run: RunId,
    /// Nombre del job tal como sale en su check.
    pub name: &'a str,
    /// Con esto se le cancela si otro llega al grupo con `cancel-in-progress`.
    pub cancel: CancelHandle,
}

struct Member {
    cancel: CancelHandle,
    /// Mientras espera, por dónde se le avisa.
    turn: Option<oneshot::Sender<Turn>>,
}

pub struct JobGroups {
    store: Store,
    members: RefCell<HashMap<JobId, Member>>,
    runs: mpsc::UnboundedSender<RunGroupEvent>,
}

impl JobGroups {
    /// El almacén también lo usa el demonio para los grupos de workflow; el receptor es por
    /// donde le llegan los [`RunGroupEvent`].
    pub fn new(store: Store) -> (Self, mpsc::UnboundedReceiver<RunGroupEvent>) {
        let (runs, events) = mpsc::unbounded_channel();
        (
            Self {
                store,
                members: RefCell::new(HashMap::new()),
                runs,
            },
            events,
        )
    }

    pub fn store(&self) -> &Store {
        &self.store
    }

    /// Pide sitio en el grupo para un job que va a arrancar y hace lo que toque con los demás:
    /// cerrar a los que sustituye, cancelar al que corre o arrancar a los que el grupo deja
    /// pasar.
    pub fn claim(&self, claimant: Claimant<'_>, group: &ResolvedConcurrency) -> Entry {
        // Su propia ejecución ya tiene el grupo entero para ella: pedirlo otra vez lo dejaría
        // esperando a sí mismo para siempre.
        match self.store.group_slot(GroupHolder::Run(claimant.run)) {
            Ok(Some(slot)) if slot.running && group_key(&slot.group) == group.key() => {
                return Entry::Admitted;
            }
            Ok(_) => {}
            Err(problem) => return refused_unclaimed(group, &problem.to_string()),
        }
        let claim = match self
            .store
            .claim_group(GroupHolder::Job(claimant.job), group)
        {
            Ok(claim) => claim,
            Err(problem) => return refused_unclaimed(group, &problem.to_string()),
        };
        let reason = displaced_reason(group, claimant.name, claimant.run);
        for holder in claim.displaced {
            self.displace(holder, &reason);
        }
        if let Some(holder) = claim.cancel_running {
            self.cancel(holder);
        }
        for holder in claim.started {
            self.start(holder);
        }
        match claim.admission {
            Admission::Running => {
                self.members.borrow_mut().insert(
                    claimant.job,
                    Member {
                        cancel: claimant.cancel,
                        turn: None,
                    },
                );
                Entry::Admitted
            }
            Admission::Pending => {
                let (sender, receiver) = oneshot::channel();
                self.members.borrow_mut().insert(
                    claimant.job,
                    Member {
                        cancel: claimant.cancel,
                        turn: Some(sender),
                    },
                );
                Entry::Waiting(receiver)
            }
            Admission::Rejected => Entry::Refused {
                cancelled: true,
                reason: rejected_reason(group),
            },
        }
    }

    /// Saca al job de su grupo (terminó, o se canceló mientras esperaba) y arranca al siguiente.
    /// Si no estaba en ninguno no hace nada.
    pub fn leave(&self, job: JobId) {
        self.members.borrow_mut().remove(&job);
        match self.store.release_group(GroupHolder::Job(job)) {
            Ok(Some(next)) => self.start(next),
            Ok(None) => {}
            Err(problem) => eprintln!(
                "warning: job {job} cannot leave its concurrency group: {problem}; the next \
                 one in it starts when lcr daemon restarts"
            ),
        }
    }

    /// Le ha llegado el turno a `holder`.
    pub fn start(&self, holder: GroupHolder) {
        match holder {
            GroupHolder::Run(run) => self.tell_run(RunGroupEvent::Start(run)),
            GroupHolder::Job(job) => self.tell_job(job, Turn::Go),
        }
    }

    /// `holder` esperaba y otro más nuevo ocupa su sitio (el almacén ya lo ha sacado del grupo).
    pub fn displace(&self, holder: GroupHolder, reason: &str) {
        match holder {
            GroupHolder::Run(run) => self.tell_run(RunGroupEvent::Displaced {
                run,
                reason: reason.to_owned(),
            }),
            GroupHolder::Job(job) => self.tell_job(job, Turn::Cancelled(reason.to_owned())),
        }
    }

    /// `holder` corre y otro nuevo llega con `cancel-in-progress`.
    pub fn cancel(&self, holder: GroupHolder) {
        match holder {
            GroupHolder::Run(run) => self.tell_run(RunGroupEvent::Cancel(run)),
            GroupHolder::Job(job) => match self.members.borrow().get(&job) {
                Some(member) => member.cancel.cancel(),
                None => eprintln!(
                    "warning: job {job} should be cancelled by its concurrency group, but it \
                     does not belong to this lcr daemon"
                ),
            },
        }
    }

    fn tell_job(&self, job: JobId, turn: Turn) {
        let sender = self
            .members
            .borrow_mut()
            .get_mut(&job)
            .and_then(|member| member.turn.take());
        // Si ya no espera (se canceló a la vez), su `leave` pasa el turno al siguiente.
        if let Some(sender) = sender
            && sender.send(turn).is_err()
        {
            eprintln!("warning: job {job} stopped waiting for its concurrency group");
        }
    }

    fn tell_run(&self, event: RunGroupEvent) {
        if self.runs.send(event).is_err() {
            eprintln!("warning: lcr daemon is no longer taking runs from concurrency groups");
        }
    }
}

/// Por qué se cierra sin correr un job o una ejecución que esperaba en el grupo cuando un job
/// más nuevo ocupa su sitio (`queue: single`).
pub fn displaced_reason(group: &ResolvedConcurrency, newer_job: &str, newer_run: RunId) -> String {
    format!(
        "cancelled before it started: job `{newer_job}` of run {newer_run} is newer in the \
         concurrency group `{}` and takes its place",
        group.group
    )
}

/// Por qué se cierra sin correr un job que no cabe en la fila del grupo (`queue: max`).
pub fn rejected_reason(group: &ResolvedConcurrency) -> String {
    format!(
        "cancelled before it started: the concurrency group `{}` already has {} waiting",
        group.group,
        ConcurrencyQueue::MAX_PENDING
    )
}

/// Sin el grupo apuntado el job podría correr a la vez que otro del mismo grupo: no corre.
fn refused_unclaimed(group: &ResolvedConcurrency, problem: &str) -> Entry {
    Entry::Refused {
        cancelled: false,
        reason: format!(
            "not run: the concurrency group `{}` could not be claimed in the state database: \
             {problem}",
            group.group
        ),
    }
}

#[cfg(test)]
#[path = "job_groups_tests.rs"]
mod tests;
