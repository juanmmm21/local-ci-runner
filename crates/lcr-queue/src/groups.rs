//! Grupos de `concurrency` entre ejecuciones (ADR 0010): quién corre y quién espera en cada
//! grupo de un repo, guardado en SQLite para que el demonio lo conserve entre reinicios.
//!
//! Dentro de una misma ejecución los jobs de un grupo los serializa el [`crate::Scheduler`];
//! esto es lo que pasa cuando el grupo lo comparten ejecuciones distintas (el `concurrency` de
//! workflow, o el de un job que coincide con el de otra ejecución). Igual que en GitHub: como
//! mucho uno corre; el que llega espera, sustituye al que esperaba (`queue: single`) o se pone
//! en fila (`queue: max`, hasta 100), y con `cancel-in-progress` pide cancelar al que corre.
//!
//! El almacén solo lleva la cuenta y dice qué hay que cancelar o arrancar: cancelar de verdad
//! (contenedores, [`crate::Scheduler::cancel`]) es cosa de quien lo usa.

use std::fmt;

use lcr_exec::{JobConclusion, LogEntry};
use lcr_workflow::ConcurrencyQueue;
use lcr_workflow::plan::{ResolvedConcurrency, group_key};
use rusqlite::{Connection, OptionalExtension, Transaction, TransactionBehavior, params};

use crate::error::QueueError;
use crate::model::{JobId, RunId, Status, corrupt};
use crate::recorder::{insert_line, next_seq};
use crate::store::{Store, complete_run_as, now_ms};

/// Quién ocupa un sitio en un grupo: una ejecución entera (`concurrency` del workflow) o un job
/// (`jobs.<id>.concurrency`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum GroupHolder {
    Run(RunId),
    Job(JobId),
}

impl fmt::Display for GroupHolder {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            GroupHolder::Run(run) => write!(f, "run {run}"),
            GroupHolder::Job(job) => write!(f, "job {job}"),
        }
    }
}

/// Qué le toca al que pide entrar en un grupo.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Admission {
    /// El grupo estaba libre: puede arrancar ya.
    Running,
    /// Hay otro corriendo: espera su turno ([`Store::release_group`] lo avisará).
    Pending,
    /// `queue: max` con la fila llena: GitHub lo cancela sin que llegue a esperar. No ocupa
    /// sitio en el grupo.
    Rejected,
}

/// Resultado de [`Store::claim_group`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Claim {
    pub admission: Admission,
    /// Los que esperaban y el nuevo sustituye (`queue: single`): ya no están en el grupo y hay
    /// que cerrarlos como cancelados sin correr.
    pub displaced: Vec<GroupHolder>,
    /// El que corre en el grupo, si el nuevo trae `cancel-in-progress`: hay que cancelarlo. Sigue
    /// ocupando el grupo hasta que se libere, y entonces entra el nuevo.
    pub cancel_running: Option<GroupHolder>,
    /// Los que pasan a correr por haber encontrado el grupo con restos de alguien que terminó
    /// sin liberarlo: hay que arrancarlos.
    pub started: Vec<GroupHolder>,
}

/// Un sitio ocupado en un grupo.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GroupSlot {
    pub repository: String,
    /// El grupo tal como lo escribió el primero que lo pidió (para enseñarlo).
    pub group: String,
    pub holder: GroupHolder,
    /// `true` si corre; `false` si espera.
    pub running: bool,
    pub claimed_at: i64,
}

impl Store {
    /// Pide sitio para `holder` (ejecución o job que aún no ha terminado) en el grupo `group`
    /// de su repo, con las reglas de GitHub. Todo va en una transacción: dos `lcr` que piden a
    /// la vez el mismo grupo no pueden quedar corriendo los dos.
    pub fn claim_group(
        &self,
        holder: GroupHolder,
        group: &ResolvedConcurrency,
    ) -> Result<Claim, QueueError> {
        let tx = write_transaction(self.conn())?;
        let repository = holder_repository(&tx, holder)?;
        if let Some(slot) = slot_of(&tx, holder)? {
            return Err(QueueError::AlreadyInGroup {
                holder,
                group: slot.group,
            });
        }
        let key = group.key();
        let started: Vec<GroupHolder> = settle(&tx, &repository, &key)?.into_iter().collect();
        let members = group_slots(&tx, &repository, &key)?;
        let running = members
            .iter()
            .find(|slot| slot.running)
            .map(|slot| slot.holder);
        let pending: Vec<GroupHolder> = members
            .iter()
            .filter(|slot| !slot.running)
            .map(|slot| slot.holder)
            .collect();

        let mut claim = Claim {
            admission: Admission::Running,
            displaced: Vec::new(),
            cancel_running: None,
            started,
        };
        if let Some(running) = running {
            claim.cancel_running = group.cancel_in_progress.then_some(running);
            match group.queue {
                ConcurrencyQueue::Single => {
                    for holder in &pending {
                        delete_slot(&tx, *holder)?;
                    }
                    claim.displaced = pending;
                    claim.admission = Admission::Pending;
                }
                ConcurrencyQueue::Max if pending.len() >= ConcurrencyQueue::MAX_PENDING => {
                    claim.admission = Admission::Rejected;
                }
                ConcurrencyQueue::Max => claim.admission = Admission::Pending,
            }
        }
        if claim.admission != Admission::Rejected {
            let (run_id, job_id) = holder_columns(holder);
            // Si el grupo ya tiene dueño, se conserva cómo lo escribió el primero.
            let name = members
                .first()
                .map_or_else(|| group.group.clone(), |slot| slot.group.clone());
            tx.execute(
                "INSERT INTO concurrency_slots
                     (repository, group_key, group_name, run_id, job_id, state, claimed_at)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
                params![
                    repository,
                    key,
                    name,
                    run_id,
                    job_id,
                    if claim.admission == Admission::Running {
                        "running"
                    } else {
                        "pending"
                    },
                    now_ms(),
                ],
            )?;
        }
        tx.commit()?;
        Ok(claim)
    }

    /// Saca a `holder` de su grupo (terminó, o se canceló mientras esperaba). Si corría y había
    /// alguien esperando, el primero en llegar pasa a correr y se devuelve para arrancarlo. Si
    /// no estaba en ningún grupo no hace nada: liberar dos veces no es un error.
    pub fn release_group(&self, holder: GroupHolder) -> Result<Option<GroupHolder>, QueueError> {
        let tx = write_transaction(self.conn())?;
        let started = leave_group(&tx, holder)?;
        tx.commit()?;
        Ok(started)
    }

    /// Quién corre y quién espera en un grupo de un repo, el que corre primero y los demás por
    /// orden de llegada.
    pub fn group_slots(&self, repository: &str, group: &str) -> Result<Vec<GroupSlot>, QueueError> {
        let tx = self.conn().unchecked_transaction()?;
        let slots = group_slots(&tx, repository, &group_key(group))?;
        tx.commit()?;
        Ok(slots)
    }

    /// El sitio que ocupa `holder`, si está en algún grupo.
    pub fn group_slot(&self, holder: GroupHolder) -> Result<Option<GroupSlot>, QueueError> {
        let tx = self.conn().unchecked_transaction()?;
        let slot = slot_of(&tx, holder)?;
        tx.commit()?;
        Ok(slot)
    }

    /// Cierra como cancelada una ejecución que no llegó a correr nada (la sustituyó otra en su
    /// grupo, o su fila estaba llena): sus jobs en cola se cancelan con `reason` en el log y sale
    /// de su grupo, igual que los suyos de `jobs.<id>.concurrency`. Con algún job en curso es un
    /// error: ese hay que cancelarlo de verdad. Devuelve los que pasan a correr en los grupos
    /// que deja libres, para arrancarlos.
    pub fn cancel_pending_run(
        &self,
        run: RunId,
        reason: &str,
    ) -> Result<Vec<GroupHolder>, QueueError> {
        let tx = write_transaction(self.conn())?;
        let status: Option<String> = tx
            .query_row("SELECT status FROM runs WHERE id = ?1", [run.0], |row| {
                row.get(0)
            })
            .optional()?;
        if Status::parse(&status.ok_or(QueueError::UnknownRun(run))?)? == Status::Completed {
            return Err(QueueError::RunCompleted {
                run,
                action: "be cancelled",
            });
        }
        let running: i64 = tx.query_row(
            "SELECT COUNT(*) FROM jobs WHERE run_id = ?1 AND status = 'in_progress'",
            [run.0],
            |row| row.get(0),
        )?;
        if running > 0 {
            return Err(QueueError::RunPending {
                run,
                pending: u64::try_from(running).unwrap_or(0),
            });
        }
        let queued: Vec<i64> = tx
            .prepare("SELECT id FROM jobs WHERE run_id = ?1 AND status = 'queued' ORDER BY id")?
            .query_map([run.0], |row| row.get(0))?
            .collect::<Result<_, _>>()?;
        let now = now_ms();
        let mut started = Vec::new();
        for job in queued {
            let job = JobId(job);
            let entry = LogEntry::Runner(reason.to_owned());
            insert_line(&tx, job, next_seq(&tx, job)?, None, &entry)?;
            tx.execute(
                "UPDATE jobs SET status = 'completed', conclusion = 'cancelled', completed_at = ?2
                 WHERE id = ?1",
                params![job.0, now],
            )?;
            started.extend(leave_group(&tx, GroupHolder::Job(job))?);
        }
        // Una ejecución sin jobs daría «saltada» por las reglas de `conclude_run`; GitHub la
        // enseña como cancelada.
        complete_run_as(&tx, run, JobConclusion::Cancelled, now)?;
        started.extend(leave_group(&tx, GroupHolder::Run(run))?);
        tx.commit()?;
        Ok(started)
    }
}

/// Transacción que coge el cerrojo de escritura al empezar: con una diferida, dos procesos que
/// leen el grupo a la vez chocan al pasar a escribir (`SQLITE_BUSY` sin esperar al
/// `busy_timeout`), y uno de los dos fallaría en vez de esperar su turno.
fn write_transaction(conn: &Connection) -> Result<Transaction<'_>, QueueError> {
    Ok(Transaction::new_unchecked(
        conn,
        TransactionBehavior::Immediate,
    )?)
}

/// Limpia los grupos de todos los repos tras recuperar: quita a los que ya terminaron y, donde
/// se queda libre, pasa a correr el primero que esperaba. Devuelve los que hay que arrancar.
pub(crate) fn settle_all(tx: &Transaction<'_>) -> Result<Vec<GroupHolder>, QueueError> {
    let groups: Vec<(String, String)> = tx
        .prepare("SELECT DISTINCT repository, group_key FROM concurrency_slots ORDER BY 1, 2")?
        .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))?
        .collect::<Result<_, _>>()?;
    let mut started = Vec::new();
    for (repository, key) in groups {
        started.extend(settle(tx, &repository, &key)?);
    }
    Ok(started)
}

/// Saca a `holder` de su grupo, si está en alguno, y devuelve quién pasa a correr en él.
fn leave_group(
    tx: &Transaction<'_>,
    holder: GroupHolder,
) -> Result<Option<GroupHolder>, QueueError> {
    let Some(slot) = slot_of(tx, holder)? else {
        return Ok(None);
    };
    delete_slot(tx, holder)?;
    settle(tx, &slot.repository, &group_key(&slot.group))
}

/// Quita del grupo a los que ya terminaron sin liberarlo y, si nadie corre, pasa a correr al
/// primero que espera.
fn settle(
    tx: &Transaction<'_>,
    repository: &str,
    key: &str,
) -> Result<Option<GroupHolder>, QueueError> {
    tx.execute(
        "DELETE FROM concurrency_slots
         WHERE repository = ?1 AND group_key = ?2 AND (
             run_id IN (SELECT id FROM runs WHERE status = 'completed')
             OR job_id IN (SELECT id FROM jobs WHERE status = 'completed'))",
        params![repository, key],
    )?;
    let members = group_slots(tx, repository, key)?;
    if members.iter().any(|slot| slot.running) {
        return Ok(None);
    }
    let Some(next) = members.first() else {
        return Ok(None);
    };
    let (run_id, job_id) = holder_columns(next.holder);
    tx.execute(
        "UPDATE concurrency_slots SET state = 'running' WHERE run_id IS ?1 AND job_id IS ?2",
        params![run_id, job_id],
    )?;
    Ok(Some(next.holder))
}

fn holder_columns(holder: GroupHolder) -> (Option<i64>, Option<i64>) {
    match holder {
        GroupHolder::Run(run) => (Some(run.0), None),
        GroupHolder::Job(job) => (None, Some(job.0)),
    }
}

/// Repo del dueño, comprobando que existe y que aún no ha terminado.
fn holder_repository(tx: &Transaction<'_>, holder: GroupHolder) -> Result<String, QueueError> {
    let (sql, id) = match holder {
        GroupHolder::Run(run) => ("SELECT repository, status FROM runs WHERE id = ?1", run.0),
        GroupHolder::Job(job) => (
            "SELECT runs.repository, jobs.status FROM jobs JOIN runs ON runs.id = jobs.run_id
             WHERE jobs.id = ?1",
            job.0,
        ),
    };
    let found: Option<(String, String)> = tx
        .query_row(sql, [id], |row| Ok((row.get(0)?, row.get(1)?)))
        .optional()?;
    let Some((repository, status)) = found else {
        return Err(match holder {
            GroupHolder::Run(run) => QueueError::UnknownRun(run),
            GroupHolder::Job(job) => QueueError::UnknownJob(job),
        });
    };
    let status = Status::parse(&status)?;
    if status == Status::Completed {
        return Err(match holder {
            GroupHolder::Run(run) => QueueError::RunCompleted {
                run,
                action: "join a concurrency group",
            },
            GroupHolder::Job(job) => QueueError::InvalidTransition {
                job,
                status,
                action: "join a concurrency group",
            },
        });
    }
    Ok(repository)
}

fn delete_slot(tx: &Transaction<'_>, holder: GroupHolder) -> Result<(), QueueError> {
    let (run_id, job_id) = holder_columns(holder);
    tx.execute(
        "DELETE FROM concurrency_slots WHERE run_id IS ?1 AND job_id IS ?2",
        params![run_id, job_id],
    )?;
    Ok(())
}

const SLOT_COLUMNS: &str =
    "SELECT repository, group_name, run_id, job_id, state, claimed_at FROM concurrency_slots";

type RawSlot = (String, String, Option<i64>, Option<i64>, String, i64);

fn read_slot(row: &rusqlite::Row<'_>) -> rusqlite::Result<RawSlot> {
    Ok((
        row.get(0)?,
        row.get(1)?,
        row.get(2)?,
        row.get(3)?,
        row.get(4)?,
        row.get(5)?,
    ))
}

fn into_slot(raw: RawSlot) -> Result<GroupSlot, QueueError> {
    let (repository, group, run_id, job_id, state, claimed_at) = raw;
    let holder = match (run_id, job_id) {
        (Some(run), None) => GroupHolder::Run(RunId(run)),
        (None, Some(job)) => GroupHolder::Job(JobId(job)),
        _ => return Err(corrupt("concurrency_slots.holder", "both or neither")),
    };
    let running = match state.as_str() {
        "running" => true,
        "pending" => false,
        _ => return Err(corrupt("concurrency_slots.state", &state)),
    };
    Ok(GroupSlot {
        repository,
        group,
        holder,
        running,
        claimed_at,
    })
}

fn slot_of(tx: &Transaction<'_>, holder: GroupHolder) -> Result<Option<GroupSlot>, QueueError> {
    let (run_id, job_id) = holder_columns(holder);
    tx.query_row(
        &format!("{SLOT_COLUMNS} WHERE run_id IS ?1 AND job_id IS ?2"),
        params![run_id, job_id],
        read_slot,
    )
    .optional()?
    .map(into_slot)
    .transpose()
}

/// El que corre primero y luego los que esperan, por orden de llegada (`id` crece al insertar).
fn group_slots(
    tx: &Transaction<'_>,
    repository: &str,
    key: &str,
) -> Result<Vec<GroupSlot>, QueueError> {
    let raw: Vec<RawSlot> = tx
        .prepare(&format!(
            "{SLOT_COLUMNS} WHERE repository = ?1 AND group_key = ?2
             ORDER BY state = 'pending', id"
        ))?
        .query_map(params![repository, key], read_slot)?
        .collect::<Result<_, _>>()?;
    raw.into_iter().map(into_slot).collect()
}
