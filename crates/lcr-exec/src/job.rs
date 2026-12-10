//! El bucle de un job: arranca su contenedor, decide qué pasos corren (`if:`), los lanza con sus
//! límites de tiempo, lleva el estado del job y evalúa sus `outputs` al final. El contenedor se
//! borra siempre, acabe como acabe.

use std::collections::{HashSet, VecDeque};
use std::future::pending;
use std::path::Path;
use std::time::Duration;

use indexmap::IndexMap;
use lcr_workflow::expr::JobStatus;
use lcr_workflow::{ActionRef, ActionRuns, Step, StepAction};
use thiserror::Error;
use tokio::sync::watch;
use tokio::time::{Instant, sleep_until};

use crate::actions::{ActionStore, Resolution, ResolvedAction, short_sha};
use crate::container::{
    ContainerSpec, Engine, ExecError, ExecRequest, ImageStatus, JobContainer, OutputStream,
};
use crate::context::{
    CheckoutSkip, JobEnvironment, MAX_COMPOSITE_DEPTH, NodeRuntime, StepConclusion, StepError,
    StepPhase, StepRecord, StepsState,
};
use crate::dep_cache::{CacheVolume, DependencyCache};
use crate::docker_action::DockerStepImage;
use crate::step::{StepRun, kill_step, prepare_job_files, prepare_step_image, run_step};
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

/// Quien lanza el job se queda con esto para cancelarlo (Ctrl+C, `cancel-in-progress`…). Se
/// puede clonar: el grupo de `concurrency` del job también tiene que poder cancelarlo.
#[derive(Debug, Clone)]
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
    pub async fn cancelled(&mut self) {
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
    // `hashFiles` lee el workspace en el PC: es la misma carpeta que ve el contenedor.
    job.set_workspace(Some(spec.workspace.clone()));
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
    for (written, image) in job.docker_images() {
        let action = match &image {
            DockerStepImage::Registry(_) => "pull",
            DockerStepImage::Build { .. } => "build",
        };
        match prepare_step_image(engine, &image, |_| {}).await {
            Ok(status) => {
                let done = match (&image, status) {
                    (DockerStepImage::Registry(_), ImageStatus::Present) => "using image",
                    (DockerStepImage::Registry(_), ImageStatus::Pulled) => "pulled image",
                    (DockerStepImage::Build { .. }, ImageStatus::Present) => "using built image",
                    (DockerStepImage::Build { .. }, ImageStatus::Pulled) => "built image",
                    (_, ImageStatus::Built) => "built image",
                };
                let entry =
                    LogEntry::Runner(format!("{done} `{}` for `{written}`", image.reference()));
                on_event(JobEvent::JobLog(&entry));
                setup_messages.push(entry);
            }
            Err(error) if error.is_image_error() => {
                job_message(
                    &mut setup_messages,
                    &mut on_event,
                    AnnotationLevel::Error,
                    format!("could not {action} the image of `{written}`: {error}"),
                );
                return Ok(JobResult {
                    conclusion: JobConclusion::Failure,
                    steps: Vec::new(),
                    outputs: IndexMap::new(),
                    continue_on_error,
                    messages: setup_messages,
                });
            }
            Err(error) => return Err(error.into()),
        }
    }
    // El código de las acciones remotas se ve de solo lectura: una acción no puede tocar la
    // caché que comparten todos los jobs.
    let mut spec_with_actions = spec.clone();
    spec_with_actions
        .read_only_mounts
        .extend(job.action_mounts());
    if let Some(cache) = &spec.dependency_cache {
        spec_with_actions.cache_volumes = dependency_volumes(
            engine,
            &spec.image,
            cache,
            &mut setup_messages,
            &mut on_event,
        )
        .await;
    }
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

/// Una acción por cargar: los índices de su paso desde el entorno que la pide (`[2, 0]`, el
/// primer paso de la compuesta del paso 2) y lo escrito en su `uses:`.
type WantedAction = (Vec<usize>, ActionRef);

/// Las acciones remotas y de `docker://` de `steps`, con `prefix` delante de su índice. Las
/// locales se cargan al llegar a su paso.
fn remote_uses(steps: &[Step], prefix: &[usize]) -> Vec<WantedAction> {
    steps
        .iter()
        .enumerate()
        .filter_map(|(index, step)| match &step.action {
            StepAction::Uses { reference, .. } if !matches!(reference, ActionRef::Local(_)) => {
                let mut path = prefix.to_vec();
                path.push(index);
                Some((path, reference.clone()))
            }
            _ => None,
        })
        .collect()
}

/// Ruta para los errores de la acción de un paso anidado:
/// `jobs.build.steps[2].uses → runs.steps[0].uses`.
fn nested_uses_path(job: &JobEnvironment, path: &[usize]) -> String {
    let Some((first, rest)) = path.split_first() else {
        return String::new();
    };
    let mut text = job.step_path(*first, "uses");
    for index in rest {
        text.push_str(&format!(" → runs.steps[{index}].uses"));
    }
    text
}

/// Baja las acciones de `wanted` y, de las que sean compuestas, las remotas de sus pasos, hasta
/// [`MAX_COMPOSITE_DEPTH`] niveles (más hondo lo rechaza el paso al llegar). Lo que carga queda
/// en `job`; lo que va contando sale por `emit`. Devuelve las acciones cargadas o, si una
/// falla, el error con la ruta de su paso.
async fn fetch_tree(
    store: &ActionStore,
    workspace: &Path,
    job: &mut JobEnvironment,
    wanted: Vec<WantedAction>,
    emit: &mut impl FnMut(LogEntry),
) -> Result<Vec<ResolvedAction>, String> {
    let mut queue: VecDeque<WantedAction> = wanted.into();
    // Una misma acción en varios pasos se pide una sola vez.
    let mut loaded: IndexMap<String, ResolvedAction> = IndexMap::new();
    while let Some((path, reference)) = queue.pop_front() {
        let written = reference.as_written();
        let action = match loaded.get(&written) {
            Some(action) => action.clone(),
            None => {
                let (action, fetched) = store
                    .resolve(&reference, workspace)
                    .await
                    .map_err(|error| format!("{}: {error}", nested_uses_path(job, &path)))?;
                if let Some(fetched) = fetched {
                    let sha = short_sha(&fetched.sha);
                    if fetched.resolution == Resolution::Stale {
                        emit(LogEntry::Annotation(Annotation::runner(
                            AnnotationLevel::Warning,
                            format!(
                                "GitHub did not confirm the version of `{written}`; using the last known commit {sha}"
                            ),
                        )));
                    } else if fetched.downloaded {
                        emit(LogEntry::Runner(format!(
                            "downloaded action `{written}` ({sha})"
                        )));
                    } else {
                        emit(LogEntry::Runner(format!(
                            "using cached action `{written}` ({sha})"
                        )));
                    }
                }
                loaded.insert(written, action.clone());
                action
            }
        };
        if let ResolvedAction::Manifest { manifest, .. } = &action
            && let ActionRuns::Composite(composite) = &manifest.runs
            && path.len() <= MAX_COMPOSITE_DEPTH
        {
            queue.extend(remote_uses(&composite.steps, &path));
        }
        job.set_nested_action(&path, Ok(action));
    }
    Ok(loaded.into_values().collect())
}

/// Baja las acciones remotas (también las de dentro de las compuestas) y anota las de
/// `docker://`. Devuelve `false` si alguna no se pudo cargar: el error ya va en `messages`.
/// Volúmenes de caché de dependencias del job (ADR 0011), ya creados y con el uso apuntado. Una
/// caché es una ayuda: si Docker no la da, el job corre sin ella y lo dice en el log, como
/// `actions/cache` cuando el servicio no responde.
async fn dependency_volumes(
    engine: &Engine,
    image: &str,
    cache: &DependencyCache,
    messages: &mut Vec<LogEntry>,
    on_event: &mut impl FnMut(JobEvent<'_>),
) -> Vec<CacheVolume> {
    let home = match engine.image_home(image).await {
        Ok(Some(home)) => home,
        Ok(None) => {
            job_message(
                messages,
                on_event,
                AnnotationLevel::Notice,
                format!(
                    "no dependency caches: the image `{image}` runs as a user without a known HOME"
                ),
            );
            return Vec::new();
        }
        Err(error) => {
            job_message(
                messages,
                on_event,
                AnnotationLevel::Warning,
                format!("no dependency caches: {error}"),
            );
            return Vec::new();
        }
    };
    let volumes = cache.volumes(&home);
    if let Err(error) = engine.ensure_volumes(&volumes).await {
        job_message(
            messages,
            on_event,
            AnnotationLevel::Warning,
            format!("no dependency caches: {error}"),
        );
        return Vec::new();
    }
    if let Some(marks) = cache.marks() {
        for volume in &volumes {
            if let Err(error) = marks.touch(&volume.name) {
                // Sin la marca el volumen parece viejo y la limpieza lo borraría antes de
                // tiempo, pero el job puede usarlo igual.
                job_message(
                    messages,
                    on_event,
                    AnnotationLevel::Warning,
                    format!(
                        "cannot record the use of `{}` in {}: {error}",
                        volume.name,
                        marks.dir().display()
                    ),
                );
            }
        }
    }
    let kinds: Vec<&str> = volumes.iter().map(|volume| volume.kind.id()).collect();
    let entry = LogEntry::Runner(format!(
        "dependency caches of {} in {home}: {}",
        cache.repo(),
        kinds.join(", ")
    ));
    on_event(JobEvent::JobLog(&entry));
    messages.push(entry);
    volumes
}

async fn fetch_actions(
    store: &ActionStore,
    workspace: &Path,
    job: &mut JobEnvironment,
    messages: &mut Vec<LogEntry>,
    on_event: &mut impl FnMut(JobEvent<'_>),
) -> bool {
    let wanted = remote_uses(job.steps(), &[]);
    let mut emit = |entry: LogEntry| {
        on_event(JobEvent::JobLog(&entry));
        messages.push(entry);
    };
    match fetch_tree(store, workspace, job, wanted, &mut emit).await {
        Ok(_) => true,
        Err(message) => {
            emit(LogEntry::Annotation(Annotation::runner(
                AnnotationLevel::Error,
                message,
            )));
            false
        }
    }
}

/// Con qué se leen las acciones locales (`./ruta`) al llegar a su paso: GitHub también las
/// carga entonces, porque un paso anterior puede haberlas creado.
#[derive(Clone, Copy)]
struct LocalActions<'a> {
    store: &'a ActionStore,
    workspace: &'a Path,
}

/// Por qué se dejó de esperar a un paso.
#[derive(Debug, Clone, Copy)]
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

/// Un nivel de pasos: los del job o los de una acción compuesta.
#[derive(Default)]
struct Frame {
    steps_state: StepsState,
    /// `Some` en los pasos de una compuesta: cómo va la acción. Sus `success()` y `failure()`
    /// miran esto y no el estado del job, como en GitHub.
    action_status: Option<JobStatus>,
    /// Lo guardado con `save-state`/`GITHUB_STATE` por cada paso, para sus fases siguientes.
    states: IndexMap<usize, Env>,
    /// Plazo del `timeout-minutes` del paso que usa la compuesta, y cuánto era.
    deadline: Option<(Instant, Duration)>,
    /// Se pasó ese plazo: lo que queda de la compuesta ya no corre.
    timed_out: bool,
    /// Paso del job al que van los eventos; `None` en el nivel del job (cada paso el suyo).
    event_index: Option<usize>,
}

impl Frame {
    fn event_index(&self, index: usize) -> usize {
        self.event_index.unwrap_or(index)
    }

    /// Los pasos de una compuesta no salen como pasos del job, sino dentro del log del suyo.
    fn is_composite(&self) -> bool {
        self.action_status.is_some()
    }
}

/// Un `post` pendiente.
struct PostStep {
    index: usize,
    state: Env,
    /// Si es de una acción de dentro de una compuesta: el entorno de esos pasos como estaba,
    /// su contexto `steps` y el paso del job del que cuelga.
    nested: Option<(Box<JobEnvironment>, StepsState, usize)>,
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
    masker: Masker,
    results: Vec<StepResult>,
    messages: Vec<LogEntry>,
    /// `post` de los pasos cuya parte principal llegó a lanzarse, en orden.
    posts: Vec<PostStep>,
    /// Siguiente hueco libre para los pasos de una compuesta (ver [`StepPhase::slot`]).
    next_slot: usize,
    /// Carpetas de acciones que el contenedor ya ve, montadas o copiadas.
    mounted: HashSet<String>,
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
        masker: Masker::new(
            job.actions_runtime()
                .map(|runtime| runtime.token.as_str())
                .into_iter()
                .chain(job.secret_values()),
        ),
        results: Vec::with_capacity(step_count),
        messages: Vec::new(),
        posts: Vec::new(),
        next_slot: job.slot_count(),
        mounted: job
            .action_mounts()
            .into_iter()
            .map(|mount| mount.target)
            .collect(),
    };
    let mut top = Frame::default();
    // Como en GitHub: primero todos los `pre`, luego los pasos y al final los `post` de los
    // pasos que llegaron a correr, en orden inverso.
    for index in 0..step_count {
        if job.has_phase(index, StepPhase::Pre) {
            let result = driver
                .unit(job, &mut top, index, StepPhase::Pre, on_event)
                .await?;
            driver.finish(result, on_event);
        }
    }
    for index in 0..step_count {
        let result = driver
            .unit(job, &mut top, index, StepPhase::Main, on_event)
            .await?;
        driver.finish(result, on_event);
    }
    while let Some(post) = driver.posts.pop() {
        let result = match post.nested {
            None => {
                top.states.insert(post.index, post.state);
                driver
                    .unit(job, &mut top, post.index, StepPhase::Post, on_event)
                    .await?
            }
            Some((mut scope, steps_state, event_index)) => {
                // El `post` ve el `GITHUB_ENV` de ahora, no el de cuando corrió su paso.
                scope.sync_files_from(job);
                let mut frame = Frame {
                    steps_state,
                    states: IndexMap::from([(post.index, post.state)]),
                    event_index: Some(event_index),
                    ..Frame::default()
                };
                let result = driver
                    .unit(
                        &mut scope,
                        &mut frame,
                        post.index,
                        StepPhase::Post,
                        on_event,
                    )
                    .await?;
                job.sync_files_from(&scope);
                result
            }
        };
        driver.finish(result, on_event);
    }

    let Driver {
        stop,
        status,
        results,
        mut messages,
        masker,
        ..
    } = driver;
    let (mut outputs, errors) = job.job_outputs(&top.steps_state, status);
    for error in errors {
        job_message(
            &mut messages,
            on_event,
            AnnotationLevel::Warning,
            format!("job output skipped: {error}"),
        );
    }
    // Las salidas llegan a otros jobs por `needs` (y a GitHub): una con un secreto no sale,
    // igual que en el runner oficial.
    let secret_outputs: Vec<String> = outputs
        .iter()
        .filter(|(_, value)| masker.mask(value) != **value)
        .map(|(key, _)| key.clone())
        .collect();
    for key in secret_outputs {
        outputs.shift_remove(&key);
        job_message(
            &mut messages,
            on_event,
            AnnotationLevel::Warning,
            format!("job output `{key}` skipped: it contains a secret"),
        );
    }
    let conclusion = match (stop, status) {
        (Stop::Cancelling { timed_out: true } | Stop::Halted { timed_out: true }, _) => {
            JobConclusion::TimedOut
        }
        (_, JobStatus::Cancelled) => JobConclusion::Cancelled,
        (_, JobStatus::Failure) => JobConclusion::Failure,
        // `Skipped` solo existe en el `if:` del job; los pasos nunca lo dejan así.
        (_, JobStatus::Success | JobStatus::Skipped) => JobConclusion::Success,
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
    fn finish(&mut self, result: StepResult, on_event: &mut impl FnMut(JobEvent<'_>)) {
        on_event(JobEvent::StepFinished(&result));
        self.results.push(result);
    }

    /// Con qué estado se evalúan las condiciones de un paso de `frame`: el de la acción dentro
    /// de una compuesta (salvo si el job se está cancelando), el del job en lo demás.
    fn status_for(&self, frame: &Frame, phase: StepPhase) -> JobStatus {
        match frame.action_status {
            Some(status) if phase == StepPhase::Main && self.status != JobStatus::Cancelled => {
                status
            }
            _ => self.status,
        }
    }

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

    /// Una fase de un paso de `job` (el del job o el de una compuesta): decide si corre, la
    /// lanza y devuelve su resultado.
    async fn unit(
        &mut self,
        job: &mut JobEnvironment,
        frame: &mut Frame,
        index: usize,
        phase: StepPhase,
        on_event: &mut impl FnMut(JobEvent<'_>),
    ) -> Result<StepResult, JobError> {
        self.check_stop(on_event);
        let event_index = frame.event_index(index);
        let step = &job.steps()[index];
        let id = step.id.clone();
        let mut result = StepResult {
            index: event_index,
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
        let status = self.status_for(frame, phase);
        if frame.is_composite()
            && frame
                .deadline
                .is_some_and(|(deadline, _)| Instant::now() >= deadline)
        {
            frame.timed_out = true;
        }

        let not_run = match (self.stop, frame.timed_out) {
            (Stop::Halted { .. }, _) => {
                Some("not run: the job ran out of time to finish after being stopped")
            }
            (_, true) => Some("not run: the step that uses this composite action timed out"),
            _ => None,
        };
        if let Some(reason) = not_run {
            let entry = LogEntry::Runner(reason.to_owned());
            on_event(JobEvent::StepLog {
                index: event_index,
                entry: &entry,
            });
            result.log.push(entry);
        } else {
            match job.phase_condition(index, phase, &frame.steps_state, status) {
                Ok(false) => {}
                Ok(true) => {
                    if phase == StepPhase::Main
                        && let StepAction::Uses {
                            reference: reference @ ActionRef::Local(_),
                            ..
                        } = &job.steps()[index].action
                    {
                        let reference = reference.clone();
                        self.load_local(job, index, &reference, on_event).await?;
                    }
                    if phase == StepPhase::Main && job.composite_action(index).is_some() {
                        Box::pin(self.composite(
                            job,
                            frame,
                            index,
                            &mut result,
                            &mut outputs,
                            on_event,
                        ))
                        .await?;
                    } else {
                        let place = Place {
                            event_index,
                            nested: frame.is_composite(),
                        };
                        let checkout = if phase == StepPhase::Main {
                            job.checkout_skip(index, &frame.steps_state, status)
                        } else {
                            Ok(None)
                        };
                        match checkout {
                            Ok(Some(CheckoutSkip::Skip {
                                outputs: skipped,
                                message,
                            })) => {
                                announce(place, &mut result, on_event);
                                let entry = LogEntry::Runner(message);
                                on_event(JobEvent::StepLog {
                                    index: event_index,
                                    entry: &entry,
                                });
                                result.log.push(entry);
                                result.outcome = StepConclusion::Success;
                                result.conclusion = StepConclusion::Success;
                                outputs = skipped;
                            }
                            Err(error) => {
                                announce(place, &mut result, on_event);
                                fail_step(&mut result, &error.to_string(), event_index, on_event);
                            }
                            Ok(decision) => {
                                let state = frame.states.entry(index).or_default();
                                let ran = run_one(
                                    self.container,
                                    job,
                                    index,
                                    phase,
                                    &frame.steps_state,
                                    status,
                                    StepLimits {
                                        job_deadline: self.deadline,
                                        outer: frame.deadline,
                                        cancel: (self.stop == Stop::Running)
                                            .then_some(&mut self.cancel),
                                    },
                                    place,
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
                                    let state =
                                        frame.states.get(&index).cloned().unwrap_or_default();
                                    self.posts.push(PostStep {
                                        index,
                                        state,
                                        nested: frame.is_composite().then(|| {
                                            (
                                                Box::new(job.clone()),
                                                frame.steps_state.clone(),
                                                event_index,
                                            )
                                        }),
                                    });
                                }
                                if frame.is_composite()
                                    && matches!(ran.interrupted, Some(Interrupted::StepTimeout(_)))
                                {
                                    frame.timed_out = true;
                                }
                                self.interrupted(ran.interrupted, on_event);
                                if let Some(CheckoutSkip::Run { message }) = decision {
                                    runner_annotation(
                                        &mut result,
                                        AnnotationLevel::Notice,
                                        message,
                                        event_index,
                                        on_event,
                                    );
                                }
                            }
                        }
                    }
                }
                Err(error) => {
                    announce(
                        Place {
                            event_index,
                            nested: frame.is_composite(),
                        },
                        &mut result,
                        on_event,
                    );
                    fail_step(&mut result, &error.to_string(), event_index, on_event);
                }
            }
        }

        if result.outcome == StepConclusion::Cancelled {
            self.status = JobStatus::Cancelled;
        }
        match &mut frame.action_status {
            Some(action_status) if phase == StepPhase::Main => {
                if result.conclusion == StepConclusion::Failure {
                    *action_status = JobStatus::Failure;
                }
            }
            _ => {
                if result.conclusion == StepConclusion::Failure && self.status == JobStatus::Success
                {
                    self.status = JobStatus::Failure;
                }
            }
        }
        // Solo la parte principal cuenta en el contexto `steps`: GitHub no expone `pre` ni
        // `post` ahí.
        if phase == StepPhase::Main
            && let Some(id) = id
        {
            frame.steps_state.record(
                id,
                StepRecord {
                    outcome: result.outcome,
                    conclusion: result.conclusion,
                    outputs,
                },
            );
        }
        Ok(result)
    }

    /// Lee una acción local al llegar a su paso. Si es compuesta, baja también las remotas de
    /// dentro (GitHub hace lo mismo en ese momento) y las copia al contenedor, que ya está en
    /// marcha y no se le pueden añadir montajes. Si algo falla, el paso falla con el motivo.
    async fn load_local(
        &mut self,
        job: &mut JobEnvironment,
        index: usize,
        reference: &ActionRef,
        on_event: &mut impl FnMut(JobEvent<'_>),
    ) -> Result<(), JobError> {
        let action = self
            .local
            .store
            .resolve(reference, self.local.workspace)
            .await
            .map(|(action, _)| action)
            .map_err(|error| error.to_string());
        job.set_action(index, action);
        let wanted = match job.composite_action(index) {
            Some((_, composite)) => remote_uses(&composite.steps, &[index]),
            None => return Ok(()),
        };
        if wanted.is_empty() {
            return Ok(());
        }
        let messages = &mut self.messages;
        let mut emit = |entry: LogEntry| {
            on_event(JobEvent::JobLog(&entry));
            messages.push(entry);
        };
        let loaded = match fetch_tree(
            self.local.store,
            self.local.workspace,
            job,
            wanted,
            &mut emit,
        )
        .await
        {
            Ok(loaded) => loaded,
            Err(message) => {
                job.set_action(index, Err(message));
                return Ok(());
            }
        };
        for action in loaded {
            if let ResolvedAction::Manifest {
                mount: Some(mount), ..
            } = action
                && self.mounted.insert(mount.target.clone())
            {
                self.container
                    .copy_dir(&mount.source, &mount.target)
                    .await?;
            }
        }
        Ok(())
    }

    /// Corre los pasos de la acción compuesta del paso `index` uno a uno y deja en `result` el
    /// resultado de todos juntos: su log seguido, el fallo si alguno falla y las `outputs` de
    /// la acción.
    async fn composite(
        &mut self,
        job: &mut JobEnvironment,
        frame: &mut Frame,
        index: usize,
        result: &mut StepResult,
        outputs: &mut IndexMap<String, String>,
        on_event: &mut impl FnMut(JobEvent<'_>),
    ) -> Result<(), JobError> {
        let status = self.status_for(frame, StepPhase::Main);
        let place = Place {
            event_index: frame.event_index(index),
            nested: frame.is_composite(),
        };
        let entered = job.enter_composite(index, &frame.steps_state, status, self.next_slot);
        if let Ok(entered) = &entered {
            result.name.clone_from(&entered.name);
        }
        announce(place, result, on_event);
        let continue_on_error = job.step_continue_on_error(index, &frame.steps_state, status);
        let step_timeout = job.step_timeout(index, &frame.steps_state, status);
        let (entered, continue_on_error, step_timeout) =
            match (entered, continue_on_error, step_timeout) {
                (Ok(entered), Ok(flag), Ok(timeout)) => (entered, flag, timeout),
                (Err(error), flag, _) => {
                    setup_failed(result, &error, matches!(flag, Ok(true)), place, on_event);
                    return Ok(());
                }
                (Ok(_), Err(error), _) | (Ok(_), Ok(_), Err(error)) => {
                    fail_step(result, &error.to_string(), place.event_index, on_event);
                    return Ok(());
                }
            };
        let mut scope = entered.environment;
        self.next_slot += scope.slot_count();
        for message in entered.messages {
            on_event(JobEvent::StepLog {
                index: place.event_index,
                entry: &message,
            });
            result.log.push(message);
        }

        let own_deadline = step_timeout.map(|timeout| (Instant::now() + timeout, timeout));
        let deadline = match (own_deadline, frame.deadline) {
            (Some(own), Some(outer)) => Some(if own.0 < outer.0 { own } else { outer }),
            (own, outer) => own.or(outer),
        };
        let mut inner = Frame {
            action_status: Some(JobStatus::Success),
            deadline,
            event_index: Some(place.event_index),
            ..Frame::default()
        };
        let mut cancelled = false;
        for inner_index in 0..scope.steps().len() {
            if scope.has_phase(inner_index, StepPhase::Pre) {
                runner_annotation(
                    result,
                    AnnotationLevel::Warning,
                    format!(
                        "{} → runs.steps[{inner_index}]: the `pre` of an action inside a composite action is not run",
                        job.step_path(index, "uses")
                    ),
                    place.event_index,
                    on_event,
                );
            }
            let inner_result = self
                .unit(
                    &mut scope,
                    &mut inner,
                    inner_index,
                    StepPhase::Main,
                    on_event,
                )
                .await?;
            if result.unsupported.is_none()
                && let Some(reason) = &inner_result.unsupported
            {
                result.unsupported = Some(format!("{}: {reason}", inner_result.name));
            }
            cancelled |= inner_result.outcome == StepConclusion::Cancelled;
            result.log.extend(inner_result.log);
        }
        job.sync_files_from(&scope);

        let action_status = inner.action_status.unwrap_or_default();
        let (values, errors) = scope.composite_outputs(&inner.steps_state, action_status);
        for error in errors {
            runner_annotation(
                result,
                AnnotationLevel::Warning,
                format!("action output skipped: {error}"),
                place.event_index,
                on_event,
            );
        }
        *outputs = values;
        // El plazo era el de este paso: lo dice él. Si era el de una compuesta de fuera, lo dirá
        // la de fuera.
        if inner.timed_out
            && let (Some(own), Some(used)) = (own_deadline, deadline)
            && own.0 == used.0
        {
            runner_annotation(
                result,
                AnnotationLevel::Error,
                format!("the step has timed out after {}", minutes_text(own.1)),
                place.event_index,
                on_event,
            );
        }
        if inner.timed_out && frame.is_composite() {
            frame.timed_out = frame
                .deadline
                .is_some_and(|(outer, _)| Instant::now() >= outer);
        }
        result.outcome = if cancelled {
            StepConclusion::Cancelled
        } else if inner.timed_out || action_status == JobStatus::Failure {
            StepConclusion::Failure
        } else {
            StepConclusion::Success
        };
        result.conclusion = if result.outcome == StepConclusion::Failure && continue_on_error {
            StepConclusion::Success
        } else {
            result.outcome
        };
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
    /// Plazo del paso que usa la compuesta en la que está éste, y cuánto era.
    outer: Option<(Instant, Duration)>,
    /// `None` cuando el job ya está cancelándose: entonces solo manda el plazo.
    cancel: Option<&'a mut CancelToken>,
}

/// Dónde se cuenta un paso: a qué paso del job van sus eventos y si es de dentro de una
/// compuesta (entonces su nombre va como cabecera en el log del paso del job).
#[derive(Clone, Copy)]
struct Place {
    event_index: usize,
    nested: bool,
}

/// Dice que empieza un paso: como paso propio o, dentro de una compuesta, como cabecera en el
/// log del paso que la usa (igual que en GitHub, donde sale como un grupo plegado).
fn announce(place: Place, result: &mut StepResult, on_event: &mut impl FnMut(JobEvent<'_>)) {
    if place.nested {
        for entry in [
            LogEntry::GroupStart(result.name.clone()),
            LogEntry::GroupEnd,
        ] {
            on_event(JobEvent::StepLog {
                index: place.event_index,
                entry: &entry,
            });
            result.log.push(entry);
        }
    } else {
        on_event(JobEvent::StepStarted {
            index: place.event_index,
            name: &result.name,
        });
    }
}

/// Un paso que no se pudo ni preparar: falla con el motivo y, si es algo no soportado, lo
/// apunta como tal. Respeta `continue-on-error` igual que cualquier fallo.
fn setup_failed(
    result: &mut StepResult,
    error: &StepError,
    continue_on_error: bool,
    place: Place,
    on_event: &mut impl FnMut(JobEvent<'_>),
) {
    if let StepError::Unsupported { reason, .. } = error {
        result.unsupported = Some(reason.clone());
    }
    let text = match error {
        StepError::Unsupported { .. } => format!("not supported: {error}"),
        _ => error.to_string(),
    };
    fail_step(result, &text, place.event_index, on_event);
    if continue_on_error {
        result.conclusion = StepConclusion::Success;
    }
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
    place: Place,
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
    let event_index = place.event_index;
    let prepared = job.prepare(index, phase, steps_state, status, state);
    if let Ok(prepared) = &prepared {
        result.name.clone_from(&prepared.name);
    }
    announce(place, result, on_event);
    let continue_on_error = job.step_continue_on_error(index, steps_state, status);
    let step_timeout = job.step_timeout(index, steps_state, status);
    let (prepared, continue_on_error, step_timeout) =
        match (prepared, continue_on_error, step_timeout) {
            (Ok(prepared), Ok(flag), Ok(timeout)) => (prepared, flag, timeout),
            (Err(error), flag, _) => {
                setup_failed(result, &error, matches!(flag, Ok(true)), place, on_event);
                return Ok(not_started);
            }
            (Ok(_), Err(error), _) | (Ok(_), Ok(_), Err(error)) => {
                fail_step(result, &error.to_string(), event_index, on_event);
                return Ok(not_started);
            }
        };

    // Manda el plazo que antes llegue: el del job, el de la compuesta que contiene el paso o
    // el del propio paso.
    let mut wake_at = limits.job_deadline;
    let mut step_limit: Option<Duration> = None;
    let now = Instant::now();
    for (deadline, timeout) in limits
        .outer
        .into_iter()
        .chain(step_timeout.map(|timeout| (now + timeout, timeout)))
    {
        if deadline < wake_at {
            wake_at = deadline;
            step_limit = Some(timeout);
        }
    }
    let mut log = Vec::new();
    let finished: Result<Result<StepRun, ExecError>, Interrupted> = {
        let run = run_step(container, &prepared, masker, |entry| {
            on_event(JobEvent::StepLog {
                index: event_index,
                entry,
            });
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
            () = sleep_until(wake_at) => Err(match step_limit {
                Some(timeout) => Interrupted::StepTimeout(timeout),
                None => Interrupted::JobDeadline,
            }),
            () = cancelled => Err(Interrupted::Cancelled),
        }
    };
    result.log.append(&mut log);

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
                    event_index,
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
                        event_index,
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
                        event_index,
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
