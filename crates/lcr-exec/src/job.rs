//! El bucle de un job: arranca su contenedor, decide qué pasos corren (`if:`), los lanza con sus
//! límites de tiempo, lleva el estado del job y evalúa sus `outputs` al final. El contenedor se
//! borra siempre, acabe como acabe.

use std::future::pending;
use std::path::Path;
use std::time::Duration;

use indexmap::IndexMap;
use lcr_workflow::expr::JobStatus;
use lcr_workflow::{ActionRef, StepAction};
use thiserror::Error;
use tokio::sync::watch;
use tokio::time::{Instant, sleep_until};

use crate::actions::{ActionStore, Resolution, ResolvedAction, short_sha};
use crate::container::{ContainerSpec, Engine, ExecError, ExecRequest, JobContainer, OutputStream};
use crate::context::{
    JobEnvironment, NodeRuntime, StepConclusion, StepError, StepPhase, StepRecord, StepsState,
};
use crate::step::{StepRun, kill_step, prepare_job_files, run_step};
use crate::workflow_commands::{Annotation, AnnotationLevel, LogEntry, Masker};
use lcr_workflow::Env;

/// Lo que tienen los pasos con `always()` o `cancelled()` para terminar cuando el job se
/// cancela o se le acaba el tiempo; el mismo margen que da el runner oficial.
pub const CANCEL_GRACE: Duration = Duration::from_secs(5 * 60);

#[derive(Debug, Error)]
pub enum JobError {
    /// Un campo del job (`if`, `timeout-minutes`, `continue-on-error`) no se puede evaluar.
    #[error(transparent)]
    Workflow(#[from] StepError),
    #[error(transparent)]
    Exec(#[from] ExecError),
}

/// Cómo terminó un job: lo que acabará siendo la conclusión de su check run.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum JobConclusion {
    Success,
    Failure,
    Cancelled,
    /// Se le acabó el `timeout-minutes` del job.
    TimedOut,
    /// Su `if:` dio falso: ni siquiera se arrancó el contenedor.
    Skipped,
}

impl JobConclusion {
    pub fn as_str(self) -> &'static str {
        match self {
            JobConclusion::Success => "success",
            JobConclusion::Failure => "failure",
            JobConclusion::Cancelled => "cancelled",
            JobConclusion::TimedOut => "timed_out",
            JobConclusion::Skipped => "skipped",
        }
    }
}

/// Un paso ya terminado (o saltado).
#[derive(Debug, Clone, PartialEq)]
pub struct StepResult {
    pub index: usize,
    /// `pre` y `post` de una acción de JavaScript salen como pasos aparte, igual que en GitHub.
    pub phase: StepPhase,
    pub name: String,
    /// Resultado real, antes de `continue-on-error`.
    pub outcome: StepConclusion,
    /// Resultado tras `continue-on-error`: el que cuenta para el job.
    pub conclusion: StepConclusion,
    /// Código de salida del proceso, si llegó a terminar solo.
    pub exit_code: Option<i64>,
    /// Log ya procesado y enmascarado, con los avisos del runner sobre el paso.
    pub log: Vec<LogEntry>,
    /// `GITHUB_STEP_SUMMARY`, ya enmascarado.
    pub summary: Option<String>,
    /// Motivo si el paso usa algo que el runner aún no sabe ejecutar.
    pub unsupported: Option<String>,
}

/// Resultado de un job.
#[derive(Debug, Clone, PartialEq)]
pub struct JobResult {
    pub conclusion: JobConclusion,
    pub steps: Vec<StepResult>,
    pub outputs: IndexMap<String, String>,
    /// `continue-on-error` del job: si falla, la ejecución no se da por fallida.
    pub continue_on_error: bool,
    /// Avisos del runner sobre el job entero (tiempo agotado, salidas que no se evaluaron).
    pub messages: Vec<LogEntry>,
}

impl JobResult {
    /// Lo no soportado del job, para decirlo en el check.
    pub fn unsupported(&self) -> impl Iterator<Item = (&StepResult, &str)> {
        self.steps
            .iter()
            .filter_map(|step| step.unsupported.as_deref().map(|reason| (step, reason)))
    }

    /// Todas las anotaciones del job, las de sus pasos incluidas.
    pub fn annotations(&self) -> impl Iterator<Item = &Annotation> {
        self.messages
            .iter()
            .chain(self.steps.iter().flat_map(|step| step.log.iter()))
            .filter_map(|entry| match entry {
                LogEntry::Annotation(annotation) => Some(annotation),
                _ => None,
            })
    }
}

/// Lo que va pasando en el job, para enseñarlo en directo.
#[derive(Debug, Clone, Copy)]
pub enum JobEvent<'a> {
    StepStarted { index: usize, name: &'a str },
    StepLog { index: usize, entry: &'a LogEntry },
    StepFinished(&'a StepResult),
    JobLog(&'a LogEntry),
}

/// Quien lanza el job se queda con esto para cancelarlo (Ctrl+C, `cancel-in-progress`…).
#[derive(Debug)]
pub struct CancelHandle {
    sender: watch::Sender<bool>,
}

impl CancelHandle {
    pub fn new() -> (Self, CancelToken) {
        let (sender, receiver) = watch::channel(false);
        (
            Self { sender },
            CancelToken {
                receiver: Some(receiver),
            },
        )
    }

    pub fn cancel(&self) {
        self.sender.send_replace(true);
    }
}

/// El lado del job de [`CancelHandle`].
#[derive(Debug, Clone)]
pub struct CancelToken {
    receiver: Option<watch::Receiver<bool>>,
}

impl CancelToken {
    /// Un job que nadie va a cancelar.
    pub fn never() -> Self {
        Self { receiver: None }
    }

    pub fn is_cancelled(&self) -> bool {
        self.receiver
            .as_ref()
            .is_some_and(|receiver| *receiver.borrow())
    }

    /// Termina cuando se pide cancelar. Si el [`CancelHandle`] desaparece sin cancelar, ya no
    /// lo hará nunca.
    async fn cancelled(&mut self) {
        match &mut self.receiver {
            Some(receiver) => {
                if receiver.wait_for(|cancelled| *cancelled).await.is_err() {
                    pending::<()>().await;
                }
            }
            None => pending::<()>().await,
        }
    }
}

/// Ejecuta un job entero en un contenedor nuevo de `spec` (la imagen ya tiene que estar; ver
/// [`Engine::ensure_image`]). Las acciones remotas de sus pasos se bajan con `actions` antes de
/// arrancar el contenedor y, si alguna falla, el job falla sin correr nada, como el «Set up
/// job» de GitHub; las locales (`./ruta`) se leen del workspace al llegar a su paso. Los errores
/// de un paso (un `if:` que no se evalúa, algo no soportado) hacen fallar el paso, como en
/// GitHub; solo vuelve `Err` si falla Docker o un campo del propio job.
pub async fn run_job(
    engine: &Engine,
    spec: &ContainerSpec,
    actions: &ActionStore,
    job: &mut JobEnvironment,
    cancel: CancelToken,
    mut on_event: impl FnMut(JobEvent<'_>),
) -> Result<JobResult, JobError> {
    let continue_on_error = job.job_continue_on_error()?;
    if !job.job_condition()? {
        return Ok(JobResult {
            conclusion: JobConclusion::Skipped,
            steps: Vec::new(),
            outputs: IndexMap::new(),
            continue_on_error,
            messages: Vec::new(),
        });
    }
    let timeout = job.job_timeout()?;
    let mut setup_messages = Vec::new();
    if !fetch_actions(
        actions,
        &spec.workspace,
        job,
        &mut setup_messages,
        &mut on_event,
    )
    .await
    {
        return Ok(JobResult {
            conclusion: JobConclusion::Failure,
            steps: Vec::new(),
            outputs: IndexMap::new(),
            continue_on_error,
            messages: setup_messages,
        });
    }
    // El código de las acciones remotas se ve de solo lectura: una acción no puede tocar la
    // caché que comparten todos los jobs.
    let mut spec_with_actions = spec.clone();
    spec_with_actions
        .read_only_mounts
        .extend(job.action_mounts());
    let container = engine.start(&spec_with_actions).await?;
    let local = LocalActions {
        store: actions,
        workspace: &spec.workspace,
    };
    let result = drive(&container, job, timeout, cancel, local, &mut on_event)
        .await
        .map(|mut result| {
            setup_messages.append(&mut result.messages);
            result.messages = setup_messages;
            result
        });
    let returned = match spec.workspace_owner {
        Some((uid, gid)) => container.chown_workspace(uid, gid).await.map(Some),
        None => Ok(None),
    };
    let removed = container.remove().await;
    let mut result = result?;
    removed?;
    match returned? {
        Some(0) | None => {}
        Some(code) => job_message(
            &mut result.messages,
            &mut on_event,
            AnnotationLevel::Warning,
            format!(
                "could not give the workspace back to {uid_gid} (chown exited with {code})",
                uid_gid = spec
                    .workspace_owner
                    .map(|(uid, gid)| format!("{uid}:{gid}"))
                    .unwrap_or_default()
            ),
        ),
    }
    result.continue_on_error = continue_on_error;
    Ok(result)
}

/// Baja las acciones remotas y anota las de `docker://` de todos los pasos. Devuelve `false` si
/// alguna no se pudo cargar: el error ya va en `messages`.
async fn fetch_actions(
    store: &ActionStore,
    workspace: &Path,
    job: &mut JobEnvironment,
    messages: &mut Vec<LogEntry>,
    on_event: &mut impl FnMut(JobEvent<'_>),
) -> bool {
    let wanted: Vec<(usize, ActionRef)> = job
        .steps()
        .iter()
        .enumerate()
        .filter_map(|(index, step)| match &step.action {
            StepAction::Uses { reference, .. } if !matches!(reference, ActionRef::Local(_)) => {
                Some((index, reference.clone()))
            }
            _ => None,
        })
        .collect();
    // Una misma acción en varios pasos se pide una sola vez.
    let mut loaded: IndexMap<String, ResolvedAction> = IndexMap::new();
    for (index, reference) in wanted {
        let written = reference.as_written();
        if let Some(action) = loaded.get(&written) {
            job.set_action(index, Ok(action.clone()));
            continue;
        }
        match store.resolve(&reference, workspace).await {
            Ok((action, fetched)) => {
                if let Some(fetched) = fetched {
                    let sha = short_sha(&fetched.sha);
                    let text = match (fetched.resolution, fetched.downloaded) {
                        (_, true) => format!("downloaded action `{written}` ({sha})"),
                        (Resolution::Stale, false) => String::new(),
                        (_, false) => format!("using cached action `{written}` ({sha})"),
                    };
                    if fetched.resolution == Resolution::Stale {
                        job_message(
                            messages,
                            on_event,
                            AnnotationLevel::Warning,
                            format!(
                                "GitHub did not confirm the version of `{written}`; using the last known commit {sha}"
                            ),
                        );
                    }
                    if !text.is_empty() {
                        let entry = LogEntry::Runner(text);
                        on_event(JobEvent::JobLog(&entry));
                        messages.push(entry);
                    }
                }
                job.set_action(index, Ok(action.clone()));
                loaded.insert(written, action);
            }
            Err(error) => {
                let path = format!("jobs.{}.steps[{index}].uses", job.job().id);
                job_message(
                    messages,
                    on_event,
                    AnnotationLevel::Error,
                    format!("{path}: {error}"),
                );
                return false;
            }
        }
    }
    true
}

/// Con qué se leen las acciones locales (`./ruta`) al llegar a su paso: GitHub también las
/// carga entonces, porque un paso anterior puede haberlas creado.
#[derive(Clone, Copy)]
struct LocalActions<'a> {
    store: &'a ActionStore,
    workspace: &'a Path,
}

/// Por qué se dejó de esperar a un paso.
enum Interrupted {
    StepTimeout(Duration),
    /// Se acabó el tiempo del job o el margen tras cancelarlo.
    JobDeadline,
    Cancelled,
}

/// En qué punto de la cancelación está el job.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Stop {
    Running,
    /// Cancelado o sin tiempo: solo corren los pasos que lo piden, dentro del margen.
    Cancelling {
        timed_out: bool,
    },
    /// Se acabó también el margen: no corre nada más.
    Halted {
        timed_out: bool,
    },
}

/// Lo que va cambiando mientras corre un job.
struct Driver<'a> {
    container: &'a JobContainer,
    local: LocalActions<'a>,
    timeout: Duration,
    cancel: CancelToken,
    deadline: Instant,
    stop: Stop,
    status: JobStatus,
    steps_state: StepsState,
    masker: Masker,
    results: Vec<StepResult>,
    messages: Vec<LogEntry>,
    /// Lo guardado con `save-state`/`GITHUB_STATE` por cada paso, para sus fases siguientes.
    states: IndexMap<usize, Env>,
    /// Pasos cuya parte principal llegó a lanzarse y que tienen `post`, en orden.
    posts: Vec<usize>,
}

async fn drive(
    container: &JobContainer,
    job: &mut JobEnvironment,
    timeout: Duration,
    cancel: CancelToken,
    local: LocalActions<'_>,
    on_event: &mut impl FnMut(JobEvent<'_>),
) -> Result<JobResult, JobError> {
    prepare_job_files(container, job.run()).await?;
    job.set_image_path(container.default_path().await?);
    if job.needs_node() {
        job.set_node(find_node(container).await?);
    }

    let step_count = job.steps().len();
    let mut driver = Driver {
        container,
        local,
        timeout,
        cancel,
        deadline: Instant::now() + timeout,
        stop: Stop::Running,
        status: JobStatus::Success,
        steps_state: StepsState::default(),
        masker: Masker::default(),
        results: Vec::with_capacity(step_count),
        messages: Vec::new(),
        states: IndexMap::new(),
        posts: Vec::new(),
    };
    // Como en GitHub: primero todos los `pre`, luego los pasos y al final los `post` de los
    // pasos que llegaron a correr, en orden inverso.
    for index in 0..step_count {
        if job.has_phase(index, StepPhase::Pre) {
            driver.unit(job, index, StepPhase::Pre, on_event).await?;
        }
    }
    for index in 0..step_count {
        driver.unit(job, index, StepPhase::Main, on_event).await?;
    }
    while let Some(index) = driver.posts.pop() {
        driver.unit(job, index, StepPhase::Post, on_event).await?;
    }

    let Driver {
        stop,
        status,
        steps_state,
        results,
        mut messages,
        ..
    } = driver;
    let (outputs, errors) = job.job_outputs(&steps_state, status);
    for error in errors {
        job_message(
            &mut messages,
            on_event,
            AnnotationLevel::Warning,
            format!("job output skipped: {error}"),
        );
    }
    let conclusion = match (stop, status) {
        (Stop::Cancelling { timed_out: true } | Stop::Halted { timed_out: true }, _) => {
            JobConclusion::TimedOut
        }
        (_, JobStatus::Cancelled) => JobConclusion::Cancelled,
        (_, JobStatus::Failure) => JobConclusion::Failure,
        (_, JobStatus::Success) => JobConclusion::Success,
    };
    Ok(JobResult {
        conclusion,
        steps: results,
        outputs,
        continue_on_error: false,
        messages,
    })
}

impl Driver<'_> {
    /// Lo que haya pasado desde el paso anterior: cancelación o tiempo agotado.
    fn check_stop(&mut self, on_event: &mut impl FnMut(JobEvent<'_>)) {
        match self.stop {
            Stop::Running => {
                if self.cancel.is_cancelled() {
                    self.stop = Stop::Cancelling { timed_out: false };
                    self.status = JobStatus::Cancelled;
                    self.deadline = self.deadline.min(Instant::now() + CANCEL_GRACE);
                    job_message(
                        &mut self.messages,
                        on_event,
                        AnnotationLevel::Error,
                        "the job was cancelled".to_owned(),
                    );
                } else if Instant::now() >= self.deadline {
                    self.stop = Stop::Cancelling { timed_out: true };
                    self.status = JobStatus::Cancelled;
                    self.deadline = Instant::now() + CANCEL_GRACE;
                    job_message(
                        &mut self.messages,
                        on_event,
                        AnnotationLevel::Error,
                        timeout_message(self.timeout),
                    );
                }
            }
            Stop::Cancelling { timed_out } => {
                if Instant::now() >= self.deadline {
                    self.stop = Stop::Halted { timed_out };
                }
            }
            Stop::Halted { .. } => {}
        }
    }

    /// Una fase de un paso: decide si corre, la lanza y apunta su resultado.
    async fn unit(
        &mut self,
        job: &mut JobEnvironment,
        index: usize,
        phase: StepPhase,
        on_event: &mut impl FnMut(JobEvent<'_>),
    ) -> Result<(), JobError> {
        self.check_stop(on_event);
        let step = &job.steps()[index];
        let id = step.id.clone();
        let mut result = StepResult {
            index,
            phase,
            name: phase.step_name(&step.display_name()),
            outcome: StepConclusion::Skipped,
            conclusion: StepConclusion::Skipped,
            exit_code: None,
            log: Vec::new(),
            summary: None,
            unsupported: None,
        };
        let mut outputs = IndexMap::new();

        if let Stop::Halted { .. } = self.stop {
            result.log.push(LogEntry::Runner(
                "not run: the job ran out of time to finish after being stopped".to_owned(),
            ));
        } else {
            match job.phase_condition(index, phase, &self.steps_state, self.status) {
                Ok(false) => {}
                Ok(true) => {
                    if phase == StepPhase::Main
                        && let StepAction::Uses {
                            reference: reference @ ActionRef::Local(_),
                            ..
                        } = &job.steps()[index].action
                    {
                        let reference = reference.clone();
                        let action = self
                            .local
                            .store
                            .resolve(&reference, self.local.workspace)
                            .await
                            .map(|(action, _)| action)
                            .map_err(|error| error.to_string());
                        job.set_action(index, action);
                    }
                    let state = self.states.entry(index).or_default();
                    let ran = run_one(
                        self.container,
                        job,
                        index,
                        phase,
                        &self.steps_state,
                        self.status,
                        StepLimits {
                            job_deadline: self.deadline,
                            cancel: (self.stop == Stop::Running).then_some(&mut self.cancel),
                        },
                        &mut self.masker,
                        state,
                        &mut result,
                        &mut outputs,
                        on_event,
                    )
                    .await?;
                    if ran.started
                        && phase == StepPhase::Main
                        && job.has_phase(index, StepPhase::Post)
                    {
                        self.posts.push(index);
                    }
                    self.interrupted(ran.interrupted, on_event);
                }
                Err(error) => {
                    on_event(JobEvent::StepStarted {
                        index,
                        name: &result.name,
                    });
                    fail_step(&mut result, &error.to_string(), index, on_event);
                }
            }
        }

        if result.conclusion == StepConclusion::Failure && self.status == JobStatus::Success {
            self.status = JobStatus::Failure;
        }
        if result.outcome == StepConclusion::Cancelled {
            self.status = JobStatus::Cancelled;
        }
        // Solo la parte principal cuenta en el contexto `steps`: GitHub no expone `pre` ni
        // `post` ahí.
        if phase == StepPhase::Main
            && let Some(id) = id
        {
            self.steps_state.record(
                id,
                StepRecord {
                    outcome: result.outcome,
                    conclusion: result.conclusion,
                    outputs,
                },
            );
        }
        on_event(JobEvent::StepFinished(&result));
        self.results.push(result);
        Ok(())
    }

    fn interrupted(
        &mut self,
        interrupted: Option<Interrupted>,
        on_event: &mut impl FnMut(JobEvent<'_>),
    ) {
        match interrupted {
            None | Some(Interrupted::StepTimeout(_)) => {}
            Some(Interrupted::Cancelled) => {
                self.stop = Stop::Cancelling { timed_out: false };
                self.deadline = self.deadline.min(Instant::now() + CANCEL_GRACE);
                job_message(
                    &mut self.messages,
                    on_event,
                    AnnotationLevel::Error,
                    "the job was cancelled".to_owned(),
                );
            }
            Some(Interrupted::JobDeadline) => match self.stop {
                Stop::Running => {
                    self.stop = Stop::Cancelling { timed_out: true };
                    self.deadline = Instant::now() + CANCEL_GRACE;
                    job_message(
                        &mut self.messages,
                        on_event,
                        AnnotationLevel::Error,
                        timeout_message(self.timeout),
                    );
                }
                Stop::Cancelling { timed_out } | Stop::Halted { timed_out } => {
                    self.stop = Stop::Halted { timed_out };
                }
            },
        }
    }
}

/// Busca el `node` de la imagen. `None` si no tiene: entonces las acciones de JavaScript se
/// informan como no soportadas al llegar a su paso.
async fn find_node(container: &JobContainer) -> Result<Option<NodeRuntime>, ExecError> {
    let argv = [
        "sh".to_owned(),
        "-c".to_owned(),
        r#"node=$(command -v node) && echo "$node" && "$node" --version"#.to_owned(),
    ];
    let mut output = String::new();
    let code = container
        .exec(
            &ExecRequest {
                argv: &argv,
                env: &[],
                working_dir: "/",
            },
            |line| {
                if line.stream == OutputStream::Stdout {
                    output.push_str(&line.text);
                    output.push('\n');
                }
            },
        )
        .await?;
    Ok(if code == 0 {
        NodeRuntime::parse(&output)
    } else {
        None
    })
}

/// Cómo acabó el lanzamiento de una fase.
struct Ran {
    /// Si llegó a lanzarse (no se quedó en un error al prepararla).
    started: bool,
    interrupted: Option<Interrupted>,
}

struct StepLimits<'a> {
    job_deadline: Instant,
    /// `None` cuando el job ya está cancelándose: entonces solo manda el plazo.
    cancel: Option<&'a mut CancelToken>,
}

/// Prepara y lanza un paso cuyo `if:` dio verdadero, y rellena su resultado. Devuelve por qué se
/// cortó, si se cortó.
#[allow(clippy::too_many_arguments)]
async fn run_one(
    container: &JobContainer,
    job: &mut JobEnvironment,
    index: usize,
    phase: StepPhase,
    steps_state: &StepsState,
    status: JobStatus,
    limits: StepLimits<'_>,
    masker: &mut Masker,
    state: &mut Env,
    result: &mut StepResult,
    outputs: &mut IndexMap<String, String>,
    on_event: &mut impl FnMut(JobEvent<'_>),
) -> Result<Ran, JobError> {
    let not_started = Ran {
        started: false,
        interrupted: None,
    };
    let prepared = job.prepare(index, phase, steps_state, status, state);
    if let Ok(prepared) = &prepared {
        result.name.clone_from(&prepared.name);
    }
    on_event(JobEvent::StepStarted {
        index,
        name: &result.name,
    });
    let continue_on_error = job.step_continue_on_error(index, steps_state, status);
    let step_timeout = job.step_timeout(index, steps_state, status);
    let (prepared, continue_on_error, step_timeout) =
        match (prepared, continue_on_error, step_timeout) {
            (Ok(prepared), Ok(flag), Ok(timeout)) => (prepared, flag, timeout),
            (Err(error), flag, _) => {
                if let StepError::Unsupported { reason, .. } = &error {
                    result.unsupported = Some(reason.clone());
                }
                let text = match &error {
                    StepError::Unsupported { .. } => format!("not supported: {error}"),
                    _ => error.to_string(),
                };
                fail_step(result, &text, index, on_event);
                // Lo no soportado respeta `continue-on-error` igual que cualquier fallo.
                if matches!(flag, Ok(true)) {
                    result.conclusion = StepConclusion::Success;
                }
                return Ok(not_started);
            }
            (Ok(_), Err(error), _) | (Ok(_), Ok(_), Err(error)) => {
                fail_step(result, &error.to_string(), index, on_event);
                return Ok(not_started);
            }
        };

    let step_deadline = step_timeout.map(|timeout| Instant::now() + timeout);
    let (wake_at, step_wins) = match step_deadline {
        Some(step) if step < limits.job_deadline => (step, true),
        _ => (limits.job_deadline, false),
    };
    let mut log = Vec::new();
    let finished: Result<Result<StepRun, ExecError>, Interrupted> = {
        let run = run_step(container, &prepared, masker, |entry| {
            on_event(JobEvent::StepLog { index, entry });
            log.push(entry.clone());
        });
        let cancel = limits.cancel;
        let cancelled = async {
            match cancel {
                Some(cancel) => cancel.cancelled().await,
                None => pending::<()>().await,
            }
        };
        tokio::select! {
            run = run => Ok(run),
            () = sleep_until(wake_at) => Err(if step_wins {
                Interrupted::StepTimeout(step_timeout.unwrap_or_default())
            } else {
                Interrupted::JobDeadline
            }),
            () = cancelled => Err(Interrupted::Cancelled),
        }
    };
    result.log = log;

    match finished {
        Ok(run) => {
            let run = run?;
            result.exit_code = Some(run.exit_code);
            result.outcome = if run.succeeded() {
                StepConclusion::Success
            } else {
                StepConclusion::Failure
            };
            result.conclusion = if result.outcome == StepConclusion::Failure && continue_on_error {
                StepConclusion::Success
            } else {
                result.outcome
            };
            if run.exit_code != 0 {
                runner_annotation(
                    result,
                    AnnotationLevel::Error,
                    format!("process completed with exit code {}", run.exit_code),
                    index,
                    on_event,
                );
            }
            job.apply_file_commands(&run.commands);
            outputs.clone_from(&run.commands.outputs);
            for (key, value) in &run.commands.state {
                state.insert(key.clone(), value.clone());
            }
            result.summary = run.commands.summary;
            Ok(Ran {
                started: true,
                interrupted: None,
            })
        }
        Err(interrupted) => {
            // Un paso cortado no deja `GITHUB_ENV` ni salidas: no se sabe si llegó a escribirlas
            // enteras.
            kill_step(container, prepared.slot).await?;
            match &interrupted {
                Interrupted::StepTimeout(timeout) => {
                    runner_annotation(
                        result,
                        AnnotationLevel::Error,
                        format!("the step has timed out after {}", minutes_text(*timeout)),
                        index,
                        on_event,
                    );
                    result.outcome = StepConclusion::Failure;
                    result.conclusion = if continue_on_error {
                        StepConclusion::Success
                    } else {
                        StepConclusion::Failure
                    };
                }
                Interrupted::JobDeadline | Interrupted::Cancelled => {
                    runner_annotation(
                        result,
                        AnnotationLevel::Error,
                        "the step was cancelled".to_owned(),
                        index,
                        on_event,
                    );
                    result.outcome = StepConclusion::Cancelled;
                    result.conclusion = StepConclusion::Cancelled;
                }
            }
            Ok(Ran {
                started: true,
                interrupted: Some(interrupted),
            })
        }
    }
}

fn job_message(
    messages: &mut Vec<LogEntry>,
    on_event: &mut impl FnMut(JobEvent<'_>),
    level: AnnotationLevel,
    text: String,
) {
    let entry = LogEntry::Annotation(Annotation::runner(level, text));
    on_event(JobEvent::JobLog(&entry));
    messages.push(entry);
}

/// Marca un paso como fallido por algo que dice el runner (no el proceso).
fn fail_step(
    result: &mut StepResult,
    message: &str,
    index: usize,
    on_event: &mut impl FnMut(JobEvent<'_>),
) {
    runner_annotation(
        result,
        AnnotationLevel::Error,
        message.to_owned(),
        index,
        on_event,
    );
    result.outcome = StepConclusion::Failure;
    result.conclusion = StepConclusion::Failure;
}

fn runner_annotation(
    result: &mut StepResult,
    level: AnnotationLevel,
    message: String,
    index: usize,
    on_event: &mut impl FnMut(JobEvent<'_>),
) {
    let entry = LogEntry::Annotation(Annotation::runner(level, message));
    on_event(JobEvent::StepLog {
        index,
        entry: &entry,
    });
    result.log.push(entry);
}

fn timeout_message(timeout: Duration) -> String {
    format!(
        "the job has exceeded its maximum execution time of {}",
        minutes_text(timeout)
    )
}

fn minutes_text(duration: Duration) -> String {
    let minutes = duration.as_secs_f64() / 60.0;
    if minutes.fract() == 0.0 {
        format!("{minutes:.0} minutes")
    } else {
        format!("{minutes} minutes")
    }
}
