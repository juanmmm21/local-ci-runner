//! Preparación de los pasos `run` de un job: contextos de expresiones, entorno por capas,
//! `shell` y directorio de trabajo.
//!
//! Todo aquí es puro (no toca Docker): de un workflow, un job y los datos de la ejecución sale,
//! para cada paso, la orden exacta que hay que lanzar en el contenedor.

use std::path::PathBuf;
use std::time::Duration;

use indexmap::IndexMap;
use lcr_workflow::expr::{
    Contexts, EvalEnv, ExprError, ExprValue, HashFilesFn, JobStatus, evaluate_condition,
    evaluate_value, render,
};
use lcr_workflow::matrix::Combination;
use lcr_workflow::needs::Needs;
use lcr_workflow::plan::{PlanError, strategy_settings};
use lcr_workflow::{
    ActionManifest, ActionOutput, ActionRef, ActionRuns, BoolOrExpr, CompositeAction, Defaults,
    DockerAction, DockerImage, Env, Job, JobBody, NodeAction, NumberOrExpr, Step, StepAction,
    Workflow,
};
use serde_json::{Value as JsonValue, json};
use thiserror::Error;

use crate::actions::ResolvedAction;
use crate::container::{ReadOnlyMount, WORKSPACE_DIR};
use crate::docker_action::{
    ACTION_HOME_DIR, DockerRun, DockerStepImage, DockerfileOutside, build_image, split_args,
};
use crate::file_commands::{FileCommand, FileCommands, PrependPath};
use crate::shell::ShellCommand;
use crate::workflow_commands::{Annotation, AnnotationLevel, LogEntry};

/// `RUNNER_TEMP` dentro del contenedor: scripts de los pasos y ficheros de comandos. Vive en la
/// capa del contenedor, no en el host, así que desaparece con él.
pub const RUNNER_TEMP_DIR: &str = "/github/runner_temp";
/// Dónde queda el JSON del evento (`GITHUB_EVENT_PATH`).
pub const EVENT_PATH: &str = "/github/workflow/event.json";
/// Caché de herramientas de las acciones `setup-*`; la imagen de `act` la trae creada.
pub const TOOL_CACHE_DIR: &str = "/opt/hostedtoolcache";
/// `timeout-minutes` de un job que no lo pone, el mismo que GitHub.
pub const DEFAULT_JOB_TIMEOUT: Duration = Duration::from_secs(360 * 60);
/// `PATH` si la imagen no trae uno: el de serie de las imágenes de Debian y Ubuntu.
pub const FALLBACK_PATH: &str = "/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin";
/// Cuántas acciones compuestas puede haber una dentro de otra, el mismo límite que GitHub.
pub const MAX_COMPOSITE_DEPTH: usize = 10;

#[derive(Debug, Clone, PartialEq, Error)]
pub enum StepError {
    #[error("{path}: {source}")]
    Expr {
        path: String,
        #[source]
        source: ExprError,
    },
    #[error("{path}: {reason}")]
    Unsupported { path: String, reason: String },
    #[error("job `{0}` does not exist in the workflow")]
    UnknownJob(String),
    #[error("job `{job}` has no step {index}")]
    NoSuchStep { job: String, index: usize },
    #[error("{path}: must be a positive number of minutes, got `{value}`")]
    InvalidTimeout { path: String, value: String },
    /// La acción de un `uses:` no se ha podido leer (no existe, su `action.yml` está mal…).
    #[error("{path}: {message}")]
    Action { path: String, message: String },
    /// Un campo del job tiene un valor que no vale (`max-parallel: 0`).
    #[error("{path}: {message}")]
    Invalid { path: String, message: String },
}

/// Datos de la ejecución que no dependen del job: lo que GitHub pone en el contexto `github`.
#[derive(Debug, Clone, PartialEq)]
pub struct RunInfo {
    /// `owner/repo`.
    pub repository: String,
    pub sha: String,
    /// Ref completa (`refs/heads/main`, `refs/tags/v1`, `refs/pull/7/merge`).
    pub git_ref: String,
    pub event_name: String,
    /// Carga del evento tal como la manda GitHub.
    pub event: JsonValue,
    pub actor: String,
    /// Nombre del workflow (o su ruta si no tiene `name`).
    pub workflow: String,
    pub run_id: u64,
    pub run_number: u64,
    pub run_attempt: u32,
    pub head_ref: Option<String>,
    pub base_ref: Option<String>,
    pub server_url: String,
}

impl RunInfo {
    fn ref_name(&self) -> &str {
        self.git_ref
            .strip_prefix("refs/heads/")
            .or_else(|| self.git_ref.strip_prefix("refs/tags/"))
            .unwrap_or(&self.git_ref)
    }

    fn ref_type(&self) -> &'static str {
        if self.git_ref.starts_with("refs/tags/") {
            "tag"
        } else {
            "branch"
        }
    }

    fn repository_owner(&self) -> &str {
        self.repository
            .split_once('/')
            .map_or(self.repository.as_str(), |(owner, _)| owner)
    }

    fn api_url(&self) -> String {
        if self.server_url.trim_end_matches('/') == "https://github.com" {
            "https://api.github.com".to_owned()
        } else {
            format!("{}/api/v3", self.server_url.trim_end_matches('/'))
        }
    }

    fn graphql_url(&self) -> String {
        if self.server_url.trim_end_matches('/') == "https://github.com" {
            "https://api.github.com/graphql".to_owned()
        } else {
            format!("{}/api/graphql", self.server_url.trim_end_matches('/'))
        }
    }
}

/// La combinación de matriz de este job y su posición, para los contextos `matrix` y `strategy`.
#[derive(Debug, Clone, PartialEq)]
pub struct MatrixPosition {
    pub combination: Combination,
    pub index: usize,
    pub total: usize,
}

/// Cómo terminó un paso (`steps.<id>.outcome` / `conclusion`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StepConclusion {
    Success,
    Failure,
    Cancelled,
    Skipped,
}

impl StepConclusion {
    pub fn as_str(self) -> &'static str {
        match self {
            StepConclusion::Success => "success",
            StepConclusion::Failure => "failure",
            StepConclusion::Cancelled => "cancelled",
            StepConclusion::Skipped => "skipped",
        }
    }
}

/// Lo que se sabe de un paso con `id` ya terminado.
#[derive(Debug, Clone, PartialEq)]
pub struct StepRecord {
    /// Resultado real, antes de aplicar `continue-on-error`.
    pub outcome: StepConclusion,
    /// Resultado tras `continue-on-error`.
    pub conclusion: StepConclusion,
    pub outputs: IndexMap<String, String>,
}

/// El contexto `steps`: solo los pasos con `id`, como en GitHub.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct StepsState {
    records: IndexMap<String, StepRecord>,
}

impl StepsState {
    pub fn record(&mut self, id: impl Into<String>, record: StepRecord) {
        self.records.insert(id.into(), record);
    }

    pub fn get(&self, id: &str) -> Option<&StepRecord> {
        self.records.get(id)
    }

    fn to_value(&self) -> ExprValue {
        ExprValue::Object(
            self.records
                .iter()
                .map(|(id, record)| {
                    let outputs = record
                        .outputs
                        .iter()
                        .map(|(key, value)| (key.clone(), ExprValue::string(value.clone())))
                        .collect();
                    let fields = IndexMap::from([
                        ("outputs".to_owned(), ExprValue::Object(outputs)),
                        (
                            "outcome".to_owned(),
                            ExprValue::string(record.outcome.as_str()),
                        ),
                        (
                            "conclusion".to_owned(),
                            ExprValue::string(record.conclusion.as_str()),
                        ),
                    ]);
                    (id.clone(), ExprValue::Object(fields))
                })
                .collect(),
        )
    }
}

/// Qué parte de un paso se ejecuta: las acciones de JavaScript pueden tener `pre` (al empezar
/// el job) y `post` (al acabar, en orden inverso).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum StepPhase {
    Pre,
    Main,
    Post,
}

impl StepPhase {
    /// Hueco del paso en el contenedor (script, ficheros de comandos, PID): distinto para cada
    /// paso y fase de un job de `step_count` pasos.
    pub fn slot(self, index: usize, step_count: usize) -> usize {
        match self {
            StepPhase::Main => index,
            StepPhase::Pre => step_count + index,
            StepPhase::Post => 2 * step_count + index,
        }
    }

    /// Nombre del paso en esta fase, como lo enseña GitHub (`Post Run actions/checkout@v4`).
    pub fn step_name(self, name: &str) -> String {
        match self {
            StepPhase::Main => name.to_owned(),
            StepPhase::Pre => format!("Pre {name}"),
            StepPhase::Post => format!("Post {name}"),
        }
    }
}

/// Acceso del job al servicio de resultados de `lcr` (caché y artefactos, ADR 0007).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ActionsRuntime {
    /// `ACTIONS_RESULTS_URL`, con la barra final.
    pub results_url: String,
    /// `ACTIONS_RUNTIME_TOKEN`: secreto del job, se enmascara en el log.
    pub token: String,
}

impl ActionsRuntime {
    /// Variables que el runner oficial pone a las acciones (no a los `run`). Sin
    /// `ACTIONS_CACHE_SERVICE_V2`, `@actions/cache` usaría el protocolo v1, que ya no existe.
    /// `ACTIONS_CACHE_URL` también hace falta: las `@actions/cache` 4.0 que llevan
    /// `setup-python@v5` y compañía solo se creen que hay caché si existe, aunque luego hablen v2
    /// con `ACTIONS_RESULTS_URL`. Una que solo sepa v1 recibe 404 y avisa, como sin ella.
    fn insert_into(&self, env: &mut Env) {
        env.insert("ACTIONS_RUNTIME_TOKEN".to_owned(), self.token.clone());
        env.insert("ACTIONS_RESULTS_URL".to_owned(), self.results_url.clone());
        env.insert("ACTIONS_CACHE_URL".to_owned(), self.results_url.clone());
        env.insert("ACTIONS_CACHE_SERVICE_V2".to_owned(), "True".to_owned());
    }
}

/// El `node` de la imagen del job, con el que corren las acciones de JavaScript.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NodeRuntime {
    /// Ruta absoluta dentro del contenedor: se fija al empezar el job para que un `setup-node`
    /// posterior no cambie con qué Node corren las acciones, como en GitHub.
    pub path: String,
    /// Versión sin la `v` (`24.23.0`).
    pub version: String,
}

impl NodeRuntime {
    /// Lee la salida de `command -v node && node --version`: la ruta y la versión, una por línea.
    pub fn parse(output: &str) -> Option<Self> {
        let mut lines = output
            .lines()
            .map(str::trim)
            .filter(|line| !line.is_empty());
        let path = lines.next()?;
        let version = lines.next()?.strip_prefix('v')?;
        if !path.starts_with('/') {
            return None;
        }
        let runtime = Self {
            path: path.to_owned(),
            version: version.to_owned(),
        };
        runtime.major().map(|_| runtime)
    }

    pub fn major(&self) -> Option<u32> {
        self.version.split('.').next()?.parse().ok()
    }
}

/// El script que ejecuta un paso `run`, con las `${{ }}` ya sustituidas.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StepScript {
    /// Ruta dentro del contenedor.
    pub path: String,
    pub contents: String,
}

/// Un paso listo para lanzarse en el contenedor.
#[derive(Debug, Clone, PartialEq)]
pub struct PreparedStep {
    pub index: usize,
    pub phase: StepPhase,
    /// Ver [`StepPhase::slot`].
    pub slot: usize,
    /// Nombre que enseña GitHub (con las expresiones del `name` ya evaluadas).
    pub name: String,
    /// `GITHUB_ACTION`: el `id` del paso o `__run`, `__actions_checkout`…
    pub action_id: String,
    /// Script de un paso `run`; las acciones de JavaScript no llevan.
    pub script: Option<StepScript>,
    pub argv: Vec<String>,
    /// Entorno completo: variables por defecto de GitHub más workflow → job → paso.
    pub env: Env,
    /// Directorio de trabajo dentro del contenedor.
    pub working_directory: String,
    /// Avisos del runner sobre el paso antes de lanzarlo (entradas que la acción no espera…).
    pub messages: Vec<LogEntry>,
    /// `Some` en las acciones de Docker: el paso corre en un contenedor propio y no en el del
    /// job, así que `script` y `argv` van vacíos.
    pub docker: Option<DockerRun>,
}

/// Qué hacer con un `actions/checkout` cuando el workspace ya es el checkout local (ADR 0008).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CheckoutSkip {
    /// No se corre: el workspace ya tiene ese repo en ese commit. `outputs` son las que daría
    /// la acción (`ref`, `commit`) y `message` lo que se dice en el log.
    Skip {
        outputs: IndexMap<String, String>,
        message: String,
    },
    /// Se corre la acción de verdad (que sin token falla) y `message` dice por qué no se salta.
    Run { message: String },
}

/// Entradas de `actions/checkout` que el checkout local ya cumple con cualquier valor: el
/// token y las credenciales no hacen falta, la copia trae la historia entera y está limpia.
const CHECKOUT_SATISFIED_INPUTS: &[&str] = &[
    "token",
    "ssh-key",
    "ssh-known-hosts",
    "ssh-strict",
    "ssh-user",
    "persist-credentials",
    "clean",
    "fetch-depth",
    "fetch-tags",
    "show-progress",
    "set-safe-directory",
    "github-server-url",
];

/// La acción de Docker de un paso: con manifiesto (`runs.using: docker`) o `uses: docker://`.
#[derive(Debug, Clone, Copy)]
enum DockerSource<'a> {
    Manifest(&'a ResolvedAction, &'a ActionManifest, &'a DockerAction),
    Image(&'a str),
}

/// Lo que distingue a los pasos de dentro de una acción compuesta de los del job.
#[derive(Debug, Clone, PartialEq)]
struct CompositeScope {
    /// Ruta del `uses:` que abrió la compuesta, para los errores de sus `outputs`.
    uses_path: String,
    /// 1 para una compuesta usada desde el job, 2 para una usada desde ésa…
    depth: usize,
    /// `github.action_path` y `GITHUB_ACTION_PATH`: la carpeta de la acción en el contenedor.
    action_path: String,
    /// `owner/repo` y versión de una remota; vacíos en las locales.
    repository: String,
    git_ref: String,
    outputs: IndexMap<String, ActionOutput>,
}

/// Un paso `uses:` de una acción compuesta, listo para correr sus pasos uno a uno.
#[derive(Debug, Clone)]
pub struct CompositeStep {
    /// Nombre que enseña GitHub (con las expresiones del `name` ya evaluadas).
    pub name: String,
    /// Avisos sobre las entradas (inesperadas, obsoletas).
    pub messages: Vec<LogEntry>,
    /// Entorno de los pasos de la acción: con sus `inputs`, su propio contexto `steps` y el
    /// `env` del paso que la usa por debajo del de cada paso.
    pub environment: JobEnvironment,
}

/// Todo lo que comparten los pasos de un job: contextos fijos, entorno de workflow y job y
/// `defaults.run` ya combinados. Los pasos de una acción compuesta tienen el suyo propio, que
/// sale de éste con [`JobEnvironment::enter_composite`].
#[derive(Debug, Clone)]
pub struct JobEnvironment {
    job: Job,
    steps: Vec<Step>,
    run: RunInfo,
    contexts: Contexts,
    /// Entorno de workflow y job ya evaluado, en orden.
    env: Env,
    /// Lo que han ido dejando los pasos en `GITHUB_ENV`: pisa a workflow y job, y el `env` de
    /// cada paso lo pisa a él.
    file_env: Env,
    /// Rutas de `GITHUB_PATH` acumuladas.
    prepend_path: PrependPath,
    /// `PATH` de la imagen del contenedor, base para anteponer `GITHUB_PATH`.
    image_path: Option<String>,
    defaults: Defaults,
    /// Acción de cada paso `uses:` (por índice), o por qué no se pudo cargar.
    actions: IndexMap<usize, Result<ResolvedAction, String>>,
    /// `node` de la imagen, si tiene.
    node: Option<NodeRuntime>,
    /// Comienzo de la ruta de los pasos en los errores (`jobs.build.steps`).
    steps_path: String,
    /// Primer hueco de los pasos de este nivel (ver [`StepPhase::slot`]): los de una compuesta
    /// van después de los del job para que nunca compartan ficheros ni PID.
    slot_base: usize,
    /// Acciones de los pasos de las compuestas, por la ruta de índices desde este nivel
    /// (`[2, 0]` es el primer paso de la compuesta del paso 2).
    nested_actions: IndexMap<Vec<usize>, Result<ResolvedAction, String>>,
    /// `Some` si son los pasos de una acción compuesta.
    composite: Option<CompositeScope>,
    /// `env` del workflow sin evaluar: con el del job, se vuelve a evaluar cuando llegan el token
    /// o los secretos, que GitHub ya le da al `env` de esos niveles.
    workflow_env: Env,
    /// `env` del paso que usa la compuesta (y de los que envuelven a ése): pisa a `GITHUB_ENV`
    /// y lo pisa el `env` de cada paso de dentro.
    scope_env: Env,
    /// Servicio de resultados del job, si lo hay.
    runtime: Option<ActionsRuntime>,
    /// Carpeta del workspace en el PC, para `hashFiles`.
    workspace: Option<PathBuf>,
    /// `github.token` y `secrets.GITHUB_TOKEN`, si el job tiene uno.
    github_token: Option<String>,
    /// Secretos del repo (nombre en mayúsculas → valor), si la ejecución los recibe (ADR 0026).
    secrets: IndexMap<String, String>,
    /// El workspace ya es el checkout del repo de la ejecución (`lcr run`): ver
    /// [`JobEnvironment::checkout_skip`].
    local_checkout: bool,
    /// Cómo acabaron los jobs anteriores, para el `if:` del job.
    needs_status: JobStatus,
}

impl JobEnvironment {
    /// Prepara el job `job_id` del workflow. `vars` es el contexto de variables de configuración
    /// del repo (vacío si no hay). Para un job sin `needs`; los demás, con
    /// [`JobEnvironment::with_needs`].
    pub fn new(
        workflow: &Workflow,
        job_id: &str,
        matrix: Option<&MatrixPosition>,
        run: &RunInfo,
        vars: &IndexMap<String, String>,
    ) -> Result<Self, StepError> {
        Self::with_needs(workflow, job_id, matrix, run, vars, &Needs::default())
    }

    /// Como [`JobEnvironment::new`], con lo que dejaron los jobs de los que depende: el contexto
    /// `needs` (lo ven el `env` del job y sus pasos) y el estado para su `if:`.
    pub fn with_needs(
        workflow: &Workflow,
        job_id: &str,
        matrix: Option<&MatrixPosition>,
        run: &RunInfo,
        vars: &IndexMap<String, String>,
        needs: &Needs,
    ) -> Result<Self, StepError> {
        let job = workflow
            .jobs
            .get(job_id)
            .ok_or_else(|| StepError::UnknownJob(job_id.to_owned()))?
            .clone();
        let steps = match &job.body {
            JobBody::Steps(steps) => steps.clone(),
            JobBody::Reusable { uses, .. } => {
                return Err(StepError::Unsupported {
                    path: format!("jobs.{job_id}.uses"),
                    reason: format!("reusable workflows (`{uses}`) are not run yet"),
                });
            }
        };

        let mut contexts = Contexts::new();
        contexts.insert("github", github_context(run, job_id, None, None, None));
        contexts.insert("runner", runner_context());
        contexts.insert(
            "vars",
            ExprValue::Object(
                vars.iter()
                    .map(|(key, value)| (key.clone(), ExprValue::string(value.clone())))
                    .collect(),
            ),
        );
        // Sin secretos ni token, cualquier `secrets.X` vale cadena vacía, igual que un secreto
        // que no existe en GitHub; los ponen `set_secrets` y `set_github_token`.
        contexts.insert("secrets", ExprValue::Object(IndexMap::new()));
        contexts.insert("inputs", inputs_context(workflow, run));
        if let Some(position) = matrix {
            contexts.insert(
                "matrix",
                ExprValue::Object(
                    position
                        .combination
                        .iter()
                        .map(|(key, value)| (key.clone(), ExprValue::from(value)))
                        .collect(),
                ),
            );
        }
        let strategy = strategy_context(&job, matrix, &contexts)?;
        contexts.insert("strategy", strategy);
        contexts.insert("job", job_context(JobStatus::Success));
        // Un job sin `needs` lo ve vacío, como en GitHub.
        contexts.insert("needs", needs.context());

        let env = render_job_env(&workflow.env, &job, &contexts)?;

        // `defaults.run` del job manda campo a campo sobre el del workflow.
        let defaults = Defaults {
            shell: job
                .defaults
                .shell
                .clone()
                .or_else(|| workflow.defaults.shell.clone()),
            working_directory: job
                .defaults
                .working_directory
                .clone()
                .or_else(|| workflow.defaults.working_directory.clone()),
        };

        Ok(Self {
            steps_path: format!("jobs.{}.steps", job.id),
            job,
            steps,
            run: run.clone(),
            contexts,
            env,
            file_env: Env::new(),
            prepend_path: PrependPath::default(),
            image_path: None,
            defaults,
            actions: IndexMap::new(),
            node: None,
            slot_base: 0,
            nested_actions: IndexMap::new(),
            composite: None,
            workflow_env: workflow.env.clone(),
            scope_env: Env::new(),
            runtime: None,
            workspace: None,
            github_token: None,
            secrets: IndexMap::new(),
            local_checkout: false,
            needs_status: needs.status,
        })
    }

    /// Lo que ha dado cargar la acción del paso `index` (ver [`crate::ActionStore::resolve`]).
    pub fn set_action(&mut self, index: usize, action: Result<ResolvedAction, String>) {
        self.actions.insert(index, action);
    }

    pub fn action(&self, index: usize) -> Option<&Result<ResolvedAction, String>> {
        self.actions.get(&index)
    }

    /// Lo que ha dado cargar la acción de un paso de dentro de una compuesta: `path` son los
    /// índices desde este nivel (`[2, 0]`, el primer paso de la compuesta del paso 2). Con un
    /// solo índice es lo mismo que [`JobEnvironment::set_action`].
    pub fn set_nested_action(&mut self, path: &[usize], action: Result<ResolvedAction, String>) {
        match path {
            [] => {}
            [index] => self.set_action(*index, action),
            _ => {
                self.nested_actions.insert(path.to_vec(), action);
            }
        }
    }

    /// La acción compuesta del paso `index`, si lo es y ya está cargada.
    pub fn composite_action(&self, index: usize) -> Option<(&ResolvedAction, &CompositeAction)> {
        match self.actions.get(&index) {
            Some(Ok(action @ ResolvedAction::Manifest { manifest, .. })) => match &manifest.runs {
                ActionRuns::Composite(composite) => Some((action, composite)),
                _ => None,
            },
            _ => None,
        }
    }

    /// Cuántos huecos (ver [`StepPhase::slot`]) usan los pasos de este nivel.
    pub fn slot_count(&self) -> usize {
        3 * self.steps.len()
    }

    /// Si son los pasos de una acción compuesta.
    pub fn is_composite_scope(&self) -> bool {
        self.composite.is_some()
    }

    /// Prepara los pasos de la acción compuesta del paso `index`: evalúa sus entradas y su `env`
    /// con los contextos del paso, y deja un entorno propio cuyos huecos empiezan en
    /// `slot_base`. Dentro no hay `secrets` ni `defaults.run`, como en GitHub.
    pub fn enter_composite(
        &self,
        index: usize,
        steps: &StepsState,
        status: JobStatus,
        slot_base: usize,
    ) -> Result<CompositeStep, StepError> {
        let no_step = || StepError::NoSuchStep {
            job: self.job.id.clone(),
            index,
        };
        let path = |field: &str| self.step_path(index, field);
        let Some(Ok(
            action @ ResolvedAction::Manifest {
                manifest,
                container_dir,
                ..
            },
        )) = self.actions.get(&index)
        else {
            return Err(no_step());
        };
        let ActionRuns::Composite(composite) = &manifest.runs else {
            return Err(no_step());
        };
        let depth = self.composite.as_ref().map_or(0, |scope| scope.depth) + 1;
        if depth > MAX_COMPOSITE_DEPTH {
            return Err(StepError::Action {
                path: path("uses"),
                message: format!(
                    "{} nested more than {MAX_COMPOSITE_DEPTH} levels deep, which GitHub does not allow",
                    action.describe()
                ),
            });
        }

        let (step, _, contexts, env) = self.step_scope(index, steps, status)?;
        let StepAction::Uses { reference, with } = &step.action else {
            return Err(no_step());
        };
        let hash = |patterns: &[String]| self.hash_files(patterns);
        let eval = EvalEnv {
            status,
            hash_files: Some(&hash),
            ..EvalEnv::new(&contexts)
        };
        let name = match &step.name {
            Some(name) => render(name, &eval).map_err(|source| StepError::Expr {
                path: path("name"),
                source,
            })?,
            None => step.display_name(),
        };
        let mut messages = Vec::new();
        let inputs = action_inputs(manifest, with, &eval, &path, &mut messages)?;

        let mut scope_env = self.scope_env.clone();
        for key in step.env.keys() {
            if let Some(value) = env.get(key) {
                scope_env.insert(key.clone(), value.clone());
            }
        }
        let mut child_contexts = self.contexts.clone();
        child_contexts.forbid("secrets");
        child_contexts.insert(
            "inputs",
            ExprValue::Object(
                inputs
                    .into_iter()
                    .map(|(name, value)| (name, ExprValue::String(value)))
                    .collect(),
            ),
        );
        let mut actions = IndexMap::new();
        let mut nested_actions = IndexMap::new();
        for (key, nested) in &self.nested_actions {
            match key.as_slice() {
                [first, inner] if *first == index => {
                    actions.insert(*inner, nested.clone());
                }
                [first, rest @ ..] if *first == index => {
                    nested_actions.insert(rest.to_vec(), nested.clone());
                }
                _ => {}
            }
        }
        let (repository, git_ref) = remote_identity(reference);
        let environment = JobEnvironment {
            job: self.job.clone(),
            steps: composite.steps.clone(),
            run: self.run.clone(),
            contexts: child_contexts,
            env: self.env.clone(),
            file_env: self.file_env.clone(),
            prepend_path: self.prepend_path.clone(),
            image_path: self.image_path.clone(),
            defaults: Defaults::default(),
            actions,
            node: self.node.clone(),
            steps_path: format!("{} → runs.steps", path("uses")),
            slot_base,
            nested_actions,
            composite: Some(CompositeScope {
                uses_path: path("uses"),
                depth,
                action_path: container_dir.clone(),
                repository,
                git_ref,
                outputs: manifest.outputs.clone(),
            }),
            workflow_env: self.workflow_env.clone(),
            scope_env,
            runtime: self.runtime.clone(),
            workspace: self.workspace.clone(),
            github_token: self.github_token.clone(),
            secrets: self.secrets.clone(),
            local_checkout: self.local_checkout,
            needs_status: self.needs_status,
        };
        Ok(CompositeStep {
            name,
            messages,
            environment,
        })
    }

    /// Se queda con lo que `other` (los pasos de una compuesta, o el job al llegar al `post` de
    /// una acción de dentro de una) ha acumulado de `GITHUB_ENV` y `GITHUB_PATH`: empezó con lo
    /// de éste, así que lo suyo ya lo incluye en el orden bueno.
    pub fn sync_files_from(&mut self, other: &JobEnvironment) {
        self.file_env.clone_from(&other.file_env);
        self.prepend_path.clone_from(&other.prepend_path);
    }

    /// Evalúa las `outputs` de la acción compuesta al acabar sus pasos (en un entorno de
    /// [`JobEnvironment::enter_composite`]). Una que no se puede evaluar se queda fuera y vuelve
    /// como aviso, igual que las del job.
    pub fn composite_outputs(
        &self,
        steps: &StepsState,
        status: JobStatus,
    ) -> (IndexMap<String, String>, Vec<StepError>) {
        let Some(scope) = &self.composite else {
            return (IndexMap::new(), Vec::new());
        };
        let mut contexts = self.contexts.clone();
        contexts.insert(
            "github",
            github_context(
                &self.run,
                &self.job.id,
                None,
                Some(scope),
                self.github_token.as_deref(),
            ),
        );
        contexts.insert("steps", steps.to_value());
        contexts.insert("job", job_context(status));
        contexts.insert("env", env_value(&self.visible_env()));
        let hash = |patterns: &[String]| self.hash_files(patterns);
        let eval = EvalEnv {
            status,
            hash_files: Some(&hash),
            ..EvalEnv::new(&contexts)
        };
        let mut outputs = IndexMap::new();
        let mut errors = Vec::new();
        for (key, output) in &scope.outputs {
            match render(output.value.as_deref().unwrap_or_default(), &eval) {
                Ok(value) => {
                    outputs.insert(key.clone(), value);
                }
                Err(source) => errors.push(StepError::Expr {
                    path: format!("{} (outputs.{key}.value of the action)", scope.uses_path),
                    source,
                }),
            }
        }
        (outputs, errors)
    }

    /// El `node` de la imagen, buscado al arrancar el contenedor.
    pub fn set_node(&mut self, node: Option<NodeRuntime>) {
        self.node = node;
    }

    /// Da al job acceso al servicio de resultados: sus acciones ven `ACTIONS_RUNTIME_TOKEN`,
    /// `ACTIONS_RESULTS_URL` y `ACTIONS_CACHE_SERVICE_V2`. Sin él, la caché y los artefactos no
    /// tienen dónde guardar y las acciones lo dicen.
    pub fn set_actions_runtime(&mut self, runtime: Option<ActionsRuntime>) {
        self.runtime = runtime;
    }

    /// Token del job: `github.token` y `secrets.GITHUB_TOKEN`, como el que GitHub da a cada
    /// job. Como en el runner oficial, no llega a ningún paso como variable si el workflow no lo
    /// pide. Se llama antes de entrar en compuestas (que lo heredan). Falla si con el token el
    /// `env` del workflow o del job deja de evaluarse.
    pub fn set_github_token(&mut self, token: Option<String>) -> Result<(), StepError> {
        let token = token.filter(|token| !token.is_empty());
        self.contexts.insert(
            "github",
            github_context(&self.run, &self.job.id, None, None, token.as_deref()),
        );
        self.github_token = token;
        self.refresh_secrets_context()
    }

    /// Secretos del repo para `secrets.NOMBRE` (nombres en mayúsculas). Solo los recibe una
    /// ejecución de confianza; decidirlo es de quien llama (ADR 0026). Como en GitHub, no llegan
    /// a ningún paso si el workflow no los pide, y dentro de una compuesta no se ven. Falla si
    /// con ellos el `env` del workflow o del job deja de evaluarse.
    pub fn set_secrets(&mut self, secrets: IndexMap<String, String>) -> Result<(), StepError> {
        self.secrets = secrets
            .into_iter()
            .filter(|(_, value)| !value.is_empty())
            .collect();
        self.refresh_secrets_context()
    }

    /// Todo lo que el log del job tiene que tapar desde el principio: el token y los secretos.
    pub fn secret_values(&self) -> impl Iterator<Item = &str> {
        self.github_token
            .as_deref()
            .into_iter()
            .chain(self.secrets.values().map(String::as_str))
    }

    fn refresh_secrets_context(&mut self) -> Result<(), StepError> {
        let mut secrets: IndexMap<String, ExprValue> = self
            .secrets
            .iter()
            .map(|(name, value)| (name.clone(), ExprValue::string(value.clone())))
            .collect();
        if let Some(token) = &self.github_token {
            secrets.insert("GITHUB_TOKEN".to_owned(), ExprValue::string(token.clone()));
        }
        self.contexts.insert("secrets", ExprValue::Object(secrets));
        // En GitHub el `env` del workflow y del job ya ve `secrets` y `github.token`; aquí se
        // evaluó al crear el job, sin ellos, y hay que repetirlo o se quedan vacíos.
        if self.composite.is_none() {
            self.env = render_job_env(&self.workflow_env, &self.job, &self.contexts)?;
        }
        Ok(())
    }

    /// Marca que el workspace ya es el checkout del repo y commit de la ejecución, como en
    /// `lcr run`: entonces un `actions/checkout` de ese mismo repo no se corre (ADR 0008).
    pub fn set_local_checkout(&mut self, local: bool) {
        self.local_checkout = local;
    }

    /// Si el paso `index` es un `actions/checkout` y el workspace ya es el checkout local, dice
    /// si se salta (y con qué salidas) o por qué no. `None` si no es un checkout, si el job no
    /// corre sobre el checkout local o si tiene token propio: entonces se corre como en GitHub.
    pub fn checkout_skip(
        &self,
        index: usize,
        steps: &StepsState,
        status: JobStatus,
    ) -> Result<Option<CheckoutSkip>, StepError> {
        if !self.local_checkout || self.github_token.is_some() {
            return Ok(None);
        }
        let Some(step) = self.steps.get(index) else {
            return Ok(None);
        };
        let StepAction::Uses {
            reference:
                ActionRef::Remote {
                    owner,
                    repo,
                    path: None,
                    ..
                },
            with,
        } = &step.action
        else {
            return Ok(None);
        };
        if !owner.eq_ignore_ascii_case("actions") || !repo.eq_ignore_ascii_case("checkout") {
            return Ok(None);
        }
        let (_, _, contexts, _) = self.step_scope(index, steps, status)?;
        let hash = |patterns: &[String]| self.hash_files(patterns);
        let eval = EvalEnv {
            status,
            hash_files: Some(&hash),
            ..EvalEnv::new(&contexts)
        };
        let mut inputs = IndexMap::new();
        for (key, value) in with {
            let rendered = render(value, &eval).map_err(|source| StepError::Expr {
                path: self.step_path(index, &format!("with.{key}")),
                source,
            })?;
            inputs.insert(key.to_ascii_lowercase(), rendered);
        }
        Ok(Some(checkout_decision(&self.run, &inputs)))
    }

    pub fn github_token(&self) -> Option<&str> {
        self.github_token.as_deref()
    }

    pub fn actions_runtime(&self) -> Option<&ActionsRuntime> {
        self.runtime.as_ref()
    }

    /// Carpeta del PC montada como workspace: sin ella, `hashFiles` falla con el motivo.
    pub fn set_workspace(&mut self, dir: Option<PathBuf>) {
        self.workspace = dir;
    }

    /// `hashFiles(...)` de los pasos.
    fn hash_files(&self, patterns: &[String]) -> Result<String, String> {
        match &self.workspace {
            Some(dir) => crate::hash_files::hash_files(dir, patterns),
            None => Err("the job workspace is not known".to_owned()),
        }
    }

    /// Si algún paso usa una acción de JavaScript ya cargada (las locales se cargan más tarde,
    /// así que con un `uses: ./…` también hace falta saber qué `node` hay).
    pub fn needs_node(&self) -> bool {
        self.steps
            .iter()
            .enumerate()
            .any(|(index, step)| match &step.action {
                StepAction::Uses {
                    reference: ActionRef::Local(_),
                    ..
                } => true,
                // Una compuesta puede llevar dentro una de JavaScript o una local.
                StepAction::Uses { .. } => {
                    self.node_action(index).is_some() || self.composite_action(index).is_some()
                }
                StepAction::Run(_) => false,
            })
    }

    /// Si el paso `index` tiene la fase `phase`. Todos tienen la principal; `pre` y `post` solo
    /// las acciones de JavaScript que los declaran, y `pre` solo si la acción es remota: las
    /// locales no existen aún al empezar el job, y GitHub tampoco lo corre.
    pub fn has_phase(&self, index: usize, phase: StepPhase) -> bool {
        match phase {
            StepPhase::Main => index < self.steps.len(),
            StepPhase::Pre => matches!(
                self.actions.get(&index),
                Some(Ok(ResolvedAction::Manifest { sha: Some(_), manifest, .. }))
                    if match &manifest.runs {
                        ActionRuns::Node(node) => node.pre.is_some(),
                        ActionRuns::Docker(docker) => docker.pre_entrypoint.is_some(),
                        ActionRuns::Composite(_) => false,
                    }
            ),
            StepPhase::Post => match self.manifest_runs(index) {
                Some(ActionRuns::Node(node)) => node.post.is_some(),
                Some(ActionRuns::Docker(docker)) => docker.post_entrypoint.is_some(),
                _ => false,
            },
        }
    }

    /// Lo que hay que montar en el contenedor para que vea las acciones remotas ya cargadas, una
    /// vez por commit.
    pub fn action_mounts(&self) -> Vec<ReadOnlyMount> {
        let mut mounts: Vec<ReadOnlyMount> = Vec::new();
        for action in self.actions.values().chain(self.nested_actions.values()) {
            if let Ok(ResolvedAction::Manifest {
                mount: Some(mount), ..
            }) = action
                && !mounts.iter().any(|seen| seen.target == mount.target)
            {
                mounts.push(mount.clone());
            }
        }
        mounts
    }

    /// Cómo corre la acción con manifiesto del paso `index`, si ya está cargada.
    fn manifest_runs(&self, index: usize) -> Option<&ActionRuns> {
        match self.actions.get(&index) {
            Some(Ok(ResolvedAction::Manifest { manifest, .. })) => Some(&manifest.runs),
            _ => None,
        }
    }

    /// Imágenes de las acciones de Docker ya cargadas (también las de dentro de compuestas), una
    /// vez cada una, con lo escrito en su `uses:`. Las de `Dockerfile` locales se construyen al
    /// llegar a su paso, porque su código puede cambiar; una con el `Dockerfile` fuera de la
    /// acción falla en su paso.
    pub fn docker_images(&self) -> Vec<(String, DockerStepImage)> {
        let mut images: Vec<(String, DockerStepImage)> = Vec::new();
        for action in self.actions.values().chain(self.nested_actions.values()) {
            let image = match action {
                Ok(ResolvedAction::DockerImage(image)) => (
                    format!("docker://{image}"),
                    DockerStepImage::Registry(image.clone()),
                ),
                Ok(ResolvedAction::Manifest {
                    written,
                    sha: Some(_),
                    dir,
                    manifest,
                    ..
                }) => match &manifest.runs {
                    ActionRuns::Docker(docker) => match &docker.image {
                        DockerImage::Registry(image) => {
                            (written.clone(), DockerStepImage::Registry(image.clone()))
                        }
                        DockerImage::Dockerfile(file) => match build_image(dir, file, true) {
                            Ok(image) => (written.clone(), image),
                            Err(_) => continue,
                        },
                    },
                    _ => continue,
                },
                _ => continue,
            };
            if !images.iter().any(|(_, seen)| seen == &image.1) {
                images.push(image);
            }
        }
        images
    }

    /// La acción de JavaScript del paso `index`, si lo es y ya está cargada.
    fn node_action(&self, index: usize) -> Option<(&ResolvedAction, &NodeAction)> {
        match self.actions.get(&index) {
            Some(Ok(action @ ResolvedAction::Manifest { manifest, .. })) => match &manifest.runs {
                ActionRuns::Node(node) => Some((action, node)),
                _ => None,
            },
            _ => None,
        }
    }

    /// El `PATH` de la imagen (de [`crate::JobContainer::default_path`]); sin él se usa
    /// [`FALLBACK_PATH`].
    pub fn set_image_path(&mut self, path: Option<String>) {
        self.image_path = path;
    }

    /// Aplica a los pasos siguientes lo que un paso dejó en `GITHUB_ENV` y `GITHUB_PATH`. Las
    /// salidas y el resumen no tocan el entorno: los recoge quien lleva el job.
    pub fn apply_file_commands(&mut self, commands: &FileCommands) {
        for (key, value) in &commands.env {
            self.file_env.insert(key.clone(), value.clone());
        }
        for path in &commands.path {
            self.prepend_path.add(path);
        }
    }

    pub fn job(&self) -> &Job {
        &self.job
    }

    pub fn steps(&self) -> &[Step] {
        &self.steps
    }

    pub fn run(&self) -> &RunInfo {
        &self.run
    }

    /// Prepara la parte principal del paso `index`, sin estado guardado de un `pre`.
    pub fn prepare_step(
        &self,
        index: usize,
        steps: &StepsState,
        status: JobStatus,
    ) -> Result<PreparedStep, StepError> {
        self.prepare(index, StepPhase::Main, steps, status, &Env::new())
    }

    /// Prepara la fase `phase` del paso `index` con lo que se sabe de los anteriores y el estado
    /// del job. `state` es lo que guardaron las fases anteriores del mismo paso (`save-state` o
    /// `GITHUB_STATE`); llega a la acción como `STATE_<nombre>`.
    pub fn prepare(
        &self,
        index: usize,
        phase: StepPhase,
        steps: &StepsState,
        status: JobStatus,
        state: &Env,
    ) -> Result<PreparedStep, StepError> {
        let job_id = &self.job.id;
        let step = self.steps.get(index).ok_or_else(|| StepError::NoSuchStep {
            job: job_id.clone(),
            index,
        })?;
        let path = |field: &str| self.step_path(index, field);
        let (node_action, docker_action, with) = match &step.action {
            StepAction::Run(_) => (None, None, None),
            StepAction::Uses { with, .. } => match self.actions.get(&index) {
                Some(Ok(action @ ResolvedAction::Manifest { manifest, .. })) => {
                    match &manifest.runs {
                        ActionRuns::Node(node) => {
                            (Some((action, &**manifest, node)), None, Some(with))
                        }
                        ActionRuns::Docker(docker) => (
                            None,
                            Some(DockerSource::Manifest(action, manifest, docker)),
                            Some(with),
                        ),
                        ActionRuns::Composite(_) => {
                            return Err(StepError::Unsupported {
                                path: path("uses"),
                                reason: format!(
                                    "{}, which runs step by step and not as a single process",
                                    action.describe()
                                ),
                            });
                        }
                    }
                }
                Some(Ok(ResolvedAction::DockerImage(image))) => {
                    (None, Some(DockerSource::Image(image)), Some(with))
                }
                Some(Err(message)) => {
                    return Err(StepError::Action {
                        path: path("uses"),
                        message: message.clone(),
                    });
                }
                None => {
                    return Err(StepError::Unsupported {
                        path: path("uses"),
                        reason: "actions (`uses:`) are not run yet".to_owned(),
                    });
                }
            },
        };
        if phase != StepPhase::Main && !self.has_phase(index, phase) {
            return Err(StepError::NoSuchStep {
                job: job_id.clone(),
                index,
            });
        }

        let (_, action_id, contexts, env) = self.step_scope(index, steps, status)?;
        let hash = |patterns: &[String]| self.hash_files(patterns);
        let eval = EvalEnv {
            status,
            hash_files: Some(&hash),
            ..EvalEnv::new(&contexts)
        };
        let expr_error = |field: &str| {
            let path = path(field);
            move |source| StepError::Expr { path, source }
        };

        let name = match &step.name {
            Some(name) => render(name, &eval).map_err(expr_error("name"))?,
            None => step.display_name(),
        };
        let name = phase.step_name(&name);
        let slot = self.slot_base + phase.slot(index, self.steps.len());

        if let (Some((action, manifest, node)), Some(with)) = (node_action, with) {
            let runtime = self.node_runtime(action, node, &path("uses"))?;
            let script = match phase {
                StepPhase::Pre => node.pre.as_deref(),
                StepPhase::Main => Some(node.main.as_str()),
                StepPhase::Post => node.post.as_deref(),
            }
            .unwrap_or_default();
            let ResolvedAction::Manifest { container_dir, .. } = action else {
                return Err(StepError::NoSuchStep {
                    job: job_id.clone(),
                    index,
                });
            };
            let mut messages = Vec::new();
            let inputs = action_inputs(manifest, with, &eval, &path, &mut messages)?;
            let mut process_env = self.process_env(&env, &action_id, slot);
            for (name, value) in inputs {
                process_env.insert(input_variable(&name), value);
            }
            for (key, value) in state {
                process_env.insert(format!("STATE_{key}"), value.clone());
            }
            let (repository, git_ref) = match &step.action {
                StepAction::Uses { reference, .. } => remote_identity(reference),
                StepAction::Run(_) => (String::new(), String::new()),
            };
            process_env.insert("GITHUB_ACTION_PATH".to_owned(), container_dir.clone());
            process_env.insert("GITHUB_ACTION_REPOSITORY".to_owned(), repository);
            process_env.insert("GITHUB_ACTION_REF".to_owned(), git_ref);
            if let Some(runtime) = &self.runtime {
                runtime.insert_into(&mut process_env);
            }
            return Ok(PreparedStep {
                index,
                phase,
                slot,
                name,
                env: process_env,
                action_id,
                script: None,
                argv: vec![
                    runtime.path.clone(),
                    format!("{container_dir}/{}", script.trim_start_matches("./")),
                ],
                working_directory: WORKSPACE_DIR.to_owned(),
                messages,
                docker: None,
            });
        }

        if let (Some(source), Some(with)) = (docker_action, with) {
            let mut messages = Vec::new();
            let (inputs, docker, action_env) = match source {
                DockerSource::Image(image) => {
                    // Un `docker://` no tiene manifiesto: todo `with:` llega como entrada y
                    // `args` y `entrypoint` son además los del contenedor.
                    let mut inputs = Env::new();
                    for (key, value) in with {
                        let rendered = render(value, &eval).map_err(|source| StepError::Expr {
                            path: path(&format!("with.{key}")),
                            source,
                        })?;
                        inputs.insert(key.clone(), rendered);
                    }
                    let docker = DockerRun {
                        image: DockerStepImage::Registry(image.to_owned()),
                        entrypoint: inputs
                            .get("entrypoint")
                            .filter(|entrypoint| !entrypoint.is_empty())
                            .cloned(),
                        args: inputs
                            .get("args")
                            .map(|args| split_args(args))
                            .unwrap_or_default(),
                    };
                    (inputs, docker, Env::new())
                }
                DockerSource::Manifest(action, manifest, docker) => {
                    let inputs = action_inputs(manifest, with, &eval, &path, &mut messages)?;
                    let (run, action_env) = docker_manifest_run(
                        action,
                        docker,
                        phase,
                        &inputs,
                        &contexts,
                        status,
                        &path("uses"),
                    )?;
                    (inputs, run, action_env)
                }
            };
            // El `env` de `runs` va por encima del del paso, y las variables por defecto de
            // GitHub por encima de los dos.
            let mut user_env = env.clone();
            user_env.extend(action_env);
            let mut process_env = self.process_env(&user_env, &action_id, slot);
            // `GITHUB_PATH` habla de rutas del contenedor del job; la acción usa el `PATH` de su
            // imagen salvo que el paso ponga uno a mano.
            match user_env.get("PATH") {
                Some(written) => {
                    process_env.insert("PATH".to_owned(), written.clone());
                }
                None => {
                    process_env.shift_remove("PATH");
                }
            }
            for (name, value) in inputs {
                process_env.insert(input_variable(&name), value);
            }
            for (key, value) in state {
                process_env.insert(format!("STATE_{key}"), value.clone());
            }
            let (repository, git_ref) = match &step.action {
                StepAction::Uses { reference, .. } => remote_identity(reference),
                StepAction::Run(_) => (String::new(), String::new()),
            };
            process_env.insert("GITHUB_ACTION_REPOSITORY".to_owned(), repository);
            process_env.insert("GITHUB_ACTION_REF".to_owned(), git_ref);
            process_env.insert("HOME".to_owned(), ACTION_HOME_DIR.to_owned());
            if let Some(runtime) = &self.runtime {
                runtime.insert_into(&mut process_env);
            }
            return Ok(PreparedStep {
                index,
                phase,
                slot,
                name,
                env: process_env,
                action_id,
                script: None,
                argv: Vec::new(),
                working_directory: WORKSPACE_DIR.to_owned(),
                messages,
                docker: Some(docker),
            });
        }

        let StepAction::Run(script) = &step.action else {
            return Err(StepError::NoSuchStep {
                job: job_id.clone(),
                index,
            });
        };
        let script = render(script, &eval).map_err(expr_error("run"))?;

        let (shell, shell_path) = match &step.shell {
            Some(shell) => (Some(shell.as_str()), path("shell")),
            None => (
                self.defaults.shell.as_deref(),
                format!("jobs.{job_id}.defaults.run.shell"),
            ),
        };
        let shell = ShellCommand::resolve(shell).map_err(|error| StepError::Unsupported {
            path: shell_path,
            reason: error.to_string(),
        })?;
        let script_path = format!("{RUNNER_TEMP_DIR}/step-{slot}{}", shell.extension());
        let argv = shell.argv(&script_path);

        let working_directory = match step
            .working_directory
            .as_deref()
            .or(self.defaults.working_directory.as_deref())
        {
            Some(dir) => {
                let rendered = render(dir, &eval).map_err(expr_error("working-directory"))?;
                resolve_working_directory(&rendered)
            }
            None => WORKSPACE_DIR.to_owned(),
        };

        Ok(PreparedStep {
            index,
            phase,
            slot,
            name,
            env: self.process_env(&env, &action_id, slot),
            action_id,
            script: Some(StepScript {
                path: script_path,
                contents: script,
            }),
            argv,
            working_directory,
            messages: Vec::new(),
            docker: None,
        })
    }

    /// El `node` con el que corre una acción de JavaScript, o por qué no puede correr.
    fn node_runtime(
        &self,
        action: &ResolvedAction,
        node: &NodeAction,
        path: &str,
    ) -> Result<&NodeRuntime, StepError> {
        let unsupported = |reason: String| StepError::Unsupported {
            path: path.to_owned(),
            reason,
        };
        let Some(runtime) = &self.node else {
            return Err(unsupported(format!(
                "{} and the job image has no `node` to run it",
                action.describe()
            )));
        };
        // GitHub ya corre las acciones `node12`/`node16`/`node20` con un Node más nuevo: basta con
        // que el de la imagen no sea más viejo que el que pide la acción.
        let wanted: u32 = node
            .using
            .trim_start_matches("node")
            .parse()
            .unwrap_or_default();
        match runtime.major() {
            Some(major) if major >= wanted => Ok(runtime),
            _ => Err(unsupported(format!(
                "{} and needs Node {wanted} or newer, but the job image has Node {}",
                action.describe(),
                runtime.version
            ))),
        }
    }

    /// Evalúa el `pre-if` o el `post-if` de la acción del paso `index` (por defecto `always()`)
    /// o, en la fase principal, el `if:` del paso.
    pub fn phase_condition(
        &self,
        index: usize,
        phase: StepPhase,
        steps: &StepsState,
        status: JobStatus,
    ) -> Result<bool, StepError> {
        let condition = match (phase, self.manifest_runs(index)) {
            (StepPhase::Main, _) => return self.step_condition(index, steps, status),
            (StepPhase::Pre, Some(ActionRuns::Node(node))) => node.pre_if.as_deref(),
            (StepPhase::Post, Some(ActionRuns::Node(node))) => node.post_if.as_deref(),
            (StepPhase::Pre, Some(ActionRuns::Docker(docker))) => docker.pre_if.as_deref(),
            (StepPhase::Post, Some(ActionRuns::Docker(docker))) => docker.post_if.as_deref(),
            _ => {
                return Err(StepError::NoSuchStep {
                    job: self.job.id.clone(),
                    index,
                });
            }
        };
        let field = match phase {
            StepPhase::Pre => "pre-if",
            _ => "post-if",
        };
        let (_, contexts) = self.step_eval_contexts(index, steps, status)?;
        let hash = |patterns: &[String]| self.hash_files(patterns);
        let eval = EvalEnv {
            status,
            hash_files: Some(&hash),
            ..EvalEnv::new(&contexts)
        };
        evaluate_condition(Some(condition.unwrap_or("always()")), &eval).map_err(|source| {
            StepError::Expr {
                path: format!(
                    "{} (runs.{field} of the action)",
                    self.step_path(index, "uses")
                ),
                source,
            }
        })
    }

    /// Evalúa el `if:` del job (sin él, solo corre si todo va bien).
    pub fn job_condition(&self) -> Result<bool, StepError> {
        let eval = EvalEnv {
            status: self.needs_status,
            ..EvalEnv::new(&self.contexts)
        };
        evaluate_condition(self.job.if_condition.as_deref(), &eval).map_err(|source| {
            StepError::Expr {
                path: format!("jobs.{}.if", self.job.id),
                source,
            }
        })
    }

    /// `timeout-minutes` del job, o el de serie de GitHub.
    pub fn job_timeout(&self) -> Result<Duration, StepError> {
        let path = format!("jobs.{}.timeout-minutes", self.job.id);
        let timeout = minutes(
            self.job.timeout_minutes.as_ref(),
            &self.job_eval_contexts(),
            &path,
        )?;
        Ok(timeout.unwrap_or(DEFAULT_JOB_TIMEOUT))
    }

    /// `continue-on-error` del job: si falla, la ejecución no se da por fallida.
    pub fn job_continue_on_error(&self) -> Result<bool, StepError> {
        flag(
            &self.job.continue_on_error,
            &self.job_eval_contexts(),
            &format!("jobs.{}.continue-on-error", self.job.id),
        )
    }

    /// Evalúa las `outputs` del job al terminar. Una que no se puede evaluar no tumba el job:
    /// se queda fuera y vuelve como aviso, que es lo que hace GitHub.
    pub fn job_outputs(
        &self,
        steps: &StepsState,
        status: JobStatus,
    ) -> (IndexMap<String, String>, Vec<StepError>) {
        let mut contexts = self.contexts.clone();
        contexts.insert("steps", steps.to_value());
        contexts.insert("job", job_context(status));
        contexts.insert("env", env_value(&self.visible_env()));
        let hash = |patterns: &[String]| self.hash_files(patterns);
        let eval = EvalEnv {
            status,
            hash_files: Some(&hash),
            ..EvalEnv::new(&contexts)
        };
        let mut outputs = IndexMap::new();
        let mut errors = Vec::new();
        for (key, template) in &self.job.outputs {
            match render(template, &eval) {
                Ok(value) => {
                    outputs.insert(key.clone(), value);
                }
                Err(source) => errors.push(StepError::Expr {
                    path: format!("jobs.{}.outputs.{key}", self.job.id),
                    source,
                }),
            }
        }
        (outputs, errors)
    }

    /// Evalúa el `if:` de un paso. Se hace antes de su `env`, así que ve el entorno de workflow,
    /// job y `GITHUB_ENV`, pero no el suyo propio.
    pub fn step_condition(
        &self,
        index: usize,
        steps: &StepsState,
        status: JobStatus,
    ) -> Result<bool, StepError> {
        let (step, contexts) = self.step_eval_contexts(index, steps, status)?;
        let hash = |patterns: &[String]| self.hash_files(patterns);
        let eval = EvalEnv {
            status,
            hash_files: Some(&hash),
            ..EvalEnv::new(&contexts)
        };
        evaluate_condition(step.if_condition.as_deref(), &eval).map_err(|source| StepError::Expr {
            path: self.step_path(index, "if"),
            source,
        })
    }

    /// `continue-on-error` de un paso.
    pub fn step_continue_on_error(
        &self,
        index: usize,
        steps: &StepsState,
        status: JobStatus,
    ) -> Result<bool, StepError> {
        let (step, contexts) = self.step_eval_contexts(index, steps, status)?;
        flag(
            &step.continue_on_error,
            &contexts,
            &self.step_path(index, "continue-on-error"),
        )
    }

    /// `timeout-minutes` de un paso; sin él, el paso solo lo limita el del job.
    pub fn step_timeout(
        &self,
        index: usize,
        steps: &StepsState,
        status: JobStatus,
    ) -> Result<Option<Duration>, StepError> {
        let (step, contexts) = self.step_eval_contexts(index, steps, status)?;
        minutes(
            step.timeout_minutes.as_ref(),
            &contexts,
            &self.step_path(index, "timeout-minutes"),
        )
    }

    /// Ruta de un campo de un paso de este nivel para los errores
    /// (`jobs.build.steps[2].uses`, o la de dentro de una compuesta).
    pub fn step_path(&self, index: usize, field: &str) -> String {
        format!("{}[{index}].{field}", self.steps_path)
    }

    /// Contextos y entorno de un paso con su propio `env` ya evaluado: mientras se evalúa, el
    /// paso ve en `env` lo de workflow, job, `GITHUB_ENV` y la compuesta que lo contiene.
    fn step_scope(
        &self,
        index: usize,
        steps: &StepsState,
        status: JobStatus,
    ) -> Result<(&Step, String, Contexts, Env), StepError> {
        let step = self.steps.get(index).ok_or_else(|| StepError::NoSuchStep {
            job: self.job.id.clone(),
            index,
        })?;
        let action_id = self.action_id(index, step);
        let mut contexts = self.contexts.clone();
        contexts.insert(
            "github",
            github_context(
                &self.run,
                &self.job.id,
                Some(&action_id),
                self.composite.as_ref(),
                self.github_token.as_deref(),
            ),
        );
        contexts.insert("steps", steps.to_value());
        contexts.insert("job", job_context(status));
        let mut env = self.visible_env();
        let hash = |patterns: &[String]| self.hash_files(patterns);
        render_env_layer(&step.env, &mut env, &contexts, Some(&hash), |key| {
            self.step_path(index, &format!("env.{key}"))
        })?;
        contexts.insert("env", env_value(&env));
        Ok((step, action_id, contexts, env))
    }

    /// Contextos del job con el `env` de workflow y job, para sus propios campos.
    fn job_eval_contexts(&self) -> Contexts {
        let mut contexts = self.contexts.clone();
        contexts.insert("env", env_value(&self.env));
        contexts
    }

    /// Entorno de workflow y job con lo de `GITHUB_ENV` encima y, dentro de una compuesta, el
    /// `env` del paso que la usa.
    fn visible_env(&self) -> Env {
        let mut env = self.env.clone();
        for (key, value) in self.file_env.iter().chain(&self.scope_env) {
            env.insert(key.clone(), value.clone());
        }
        env
    }

    /// Contextos para los campos de un paso que se evalúan antes de su `env`.
    fn step_eval_contexts(
        &self,
        index: usize,
        steps: &StepsState,
        status: JobStatus,
    ) -> Result<(&Step, Contexts), StepError> {
        let step = self.steps.get(index).ok_or_else(|| StepError::NoSuchStep {
            job: self.job.id.clone(),
            index,
        })?;
        let mut contexts = self.contexts.clone();
        contexts.insert(
            "github",
            github_context(
                &self.run,
                &self.job.id,
                Some(&self.action_id(index, step)),
                self.composite.as_ref(),
                self.github_token.as_deref(),
            ),
        );
        contexts.insert("steps", steps.to_value());
        contexts.insert("job", job_context(status));
        contexts.insert("env", env_value(&self.visible_env()));
        Ok((step, contexts))
    }

    /// `GITHUB_ACTION` de un paso: su `id` o, sin él, un nombre que sale de lo que ejecuta
    /// (`__run`, `__actions_checkout`, `__self` para las locales), con `_2`, `_3`… si se repite.
    fn action_id(&self, index: usize, step: &Step) -> String {
        if let Some(id) = &step.id {
            return id.clone();
        }
        let base = default_action_id(step);
        let same_before = self.steps[..index]
            .iter()
            .filter(|previous| previous.id.is_none() && default_action_id(previous) == base)
            .count();
        if same_before == 0 {
            base
        } else {
            format!("{base}_{}", same_before + 1)
        }
    }

    /// Entorno del proceso. `CI` se puede pisar; las `GITHUB_*` y `RUNNER_*` por defecto no, como
    /// en GitHub, así que van después del entorno del usuario.
    fn process_env(&self, user_env: &Env, action_id: &str, slot: usize) -> Env {
        let mut env = Env::new();
        env.insert("CI".to_owned(), "true".to_owned());
        for (key, value) in user_env {
            env.insert(key.clone(), value.clone());
        }
        // `GITHUB_PATH` se antepone también a un `PATH` puesto a mano en el `env`, como en GitHub.
        if !self.prepend_path.is_empty() {
            let base = user_env
                .get("PATH")
                .cloned()
                .or_else(|| self.image_path.clone())
                .unwrap_or_else(|| FALLBACK_PATH.to_owned());
            env.insert("PATH".to_owned(), self.prepend_path.apply(&base));
        }
        for command in FileCommand::ALL {
            env.insert(command.env_var().to_owned(), command.path(slot));
        }
        // Los pasos de una compuesta ven dónde está su acción; una de JavaScript de dentro pone
        // después los suyos encima.
        if let Some(scope) = &self.composite {
            env.insert("GITHUB_ACTION_PATH".to_owned(), scope.action_path.clone());
            env.insert(
                "GITHUB_ACTION_REPOSITORY".to_owned(),
                scope.repository.clone(),
            );
            env.insert("GITHUB_ACTION_REF".to_owned(), scope.git_ref.clone());
        }
        let run = &self.run;
        let defaults = [
            ("GITHUB_ACTIONS", "true".to_owned()),
            ("GITHUB_ACTION", action_id.to_owned()),
            ("GITHUB_ACTOR", run.actor.clone()),
            ("GITHUB_API_URL", run.api_url()),
            ("GITHUB_BASE_REF", run.base_ref.clone().unwrap_or_default()),
            ("GITHUB_EVENT_NAME", run.event_name.clone()),
            ("GITHUB_EVENT_PATH", EVENT_PATH.to_owned()),
            ("GITHUB_GRAPHQL_URL", run.graphql_url()),
            ("GITHUB_HEAD_REF", run.head_ref.clone().unwrap_or_default()),
            ("GITHUB_JOB", self.job.id.clone()),
            ("GITHUB_REF", run.git_ref.clone()),
            ("GITHUB_REF_NAME", run.ref_name().to_owned()),
            ("GITHUB_REF_TYPE", run.ref_type().to_owned()),
            ("GITHUB_REPOSITORY", run.repository.clone()),
            ("GITHUB_REPOSITORY_OWNER", run.repository_owner().to_owned()),
            ("GITHUB_RUN_ATTEMPT", run.run_attempt.to_string()),
            ("GITHUB_RUN_ID", run.run_id.to_string()),
            ("GITHUB_RUN_NUMBER", run.run_number.to_string()),
            ("GITHUB_SERVER_URL", run.server_url.clone()),
            ("GITHUB_SHA", run.sha.clone()),
            ("GITHUB_WORKFLOW", run.workflow.clone()),
            ("GITHUB_WORKSPACE", WORKSPACE_DIR.to_owned()),
            ("RUNNER_ARCH", runner_arch().to_owned()),
            ("RUNNER_ENVIRONMENT", "self-hosted".to_owned()),
            ("RUNNER_NAME", "lcr".to_owned()),
            ("RUNNER_OS", "Linux".to_owned()),
            ("RUNNER_TEMP", RUNNER_TEMP_DIR.to_owned()),
            ("RUNNER_TOOL_CACHE", TOOL_CACHE_DIR.to_owned()),
        ];
        for (key, value) in defaults {
            env.insert(key.to_owned(), value);
        }
        env
    }
}

/// `owner/repo` y versión de una acción remota (`GITHUB_ACTION_REPOSITORY` y `_REF`); vacíos
/// en las demás.
fn remote_identity(reference: &ActionRef) -> (String, String) {
    match reference {
        ActionRef::Remote {
            owner,
            repo,
            git_ref,
            ..
        } => (format!("{owner}/{repo}"), git_ref.clone()),
        _ => (String::new(), String::new()),
    }
}

/// Nombre de `GITHUB_ACTION` de un paso sin `id`, antes de numerar los repetidos.
fn default_action_id(step: &Step) -> String {
    match &step.action {
        StepAction::Run(_) => "__run".to_owned(),
        StepAction::Uses { reference, .. } => {
            let raw = match reference {
                ActionRef::Remote { owner, repo, .. } => format!("{owner}_{repo}"),
                ActionRef::Local(_) => "self".to_owned(),
                ActionRef::Docker(image) => format!("docker_{image}"),
            };
            let cleaned: String = raw
                .chars()
                .map(|c| if c.is_ascii_alphanumeric() { c } else { '_' })
                .collect();
            format!("__{cleaned}")
        }
    }
}

/// Las entradas de una acción (nombre → valor): lo de `with:` o, si no, el `default` del
/// manifiesto, las dos evaluadas con los contextos del paso. Como GitHub, las entradas de
/// `with:` que la acción no declara se pasan igual con un aviso.
fn action_inputs(
    manifest: &ActionManifest,
    with: &IndexMap<String, String>,
    eval: &EvalEnv<'_>,
    path: &impl Fn(&str) -> String,
    messages: &mut Vec<LogEntry>,
) -> Result<Env, StepError> {
    let mut inputs = Env::new();
    let mut unexpected = Vec::new();
    for (key, value) in with {
        let rendered = render(value, eval).map_err(|source| StepError::Expr {
            path: path(&format!("with.{key}")),
            source,
        })?;
        match manifest
            .inputs
            .iter()
            .find(|(name, _)| name.eq_ignore_ascii_case(key))
        {
            Some((name, input)) => {
                if let Some(message) = &input.deprecation_message {
                    messages.push(warning(format!(
                        "Input '{name}' has been deprecated with message: {message}"
                    )));
                }
            }
            None => unexpected.push(format!("'{key}'")),
        }
        inputs.insert(key.clone(), rendered);
    }
    for (name, input) in &manifest.inputs {
        if inputs.keys().any(|given| given.eq_ignore_ascii_case(name)) {
            continue;
        }
        if let Some(default) = &input.default {
            let rendered = render(default, eval).map_err(|source| StepError::Expr {
                path: format!("{} (default of input `{name}`)", path("uses")),
                source,
            })?;
            inputs.insert(name.clone(), rendered);
        }
    }
    if !unexpected.is_empty() {
        let valid: Vec<String> = manifest
            .inputs
            .keys()
            .map(|name| format!("'{name}'"))
            .collect();
        messages.push(warning(format!(
            "Unexpected input(s) {}, valid inputs are [{}]",
            unexpected.join(", "),
            valid.join(", ")
        )));
    }
    Ok(inputs)
}

/// Contenedor y `env` de una acción de Docker con manifiesto en la fase `phase`. `runs.env` y
/// `runs.args` se evalúan con el contexto `inputs` de la acción; los argumentos solo van a la
/// parte principal: `pre-entrypoint` y `post-entrypoint` son scripts sueltos (ADR 0006).
fn docker_manifest_run(
    action: &ResolvedAction,
    docker: &DockerAction,
    phase: StepPhase,
    inputs: &Env,
    contexts: &Contexts,
    status: JobStatus,
    uses_path: &str,
) -> Result<(DockerRun, Env), StepError> {
    let ResolvedAction::Manifest { dir, sha, .. } = action else {
        return Err(StepError::Action {
            path: uses_path.to_owned(),
            message: format!("{} has no manifest", action.describe()),
        });
    };
    let image = match &docker.image {
        DockerImage::Registry(image) => DockerStepImage::Registry(image.clone()),
        DockerImage::Dockerfile(file) => {
            build_image(dir, file, sha.is_some()).map_err(|DockerfileOutside(file)| {
                StepError::Action {
                    path: uses_path.to_owned(),
                    message: format!(
                        "{}: `runs.image` `{file}` is not a Dockerfile inside the action",
                        action.describe()
                    ),
                }
            })?
        }
    };
    let mut contexts = contexts.clone();
    contexts.insert(
        "inputs",
        ExprValue::Object(
            inputs
                .iter()
                .map(|(name, value)| (name.clone(), ExprValue::string(value.clone())))
                .collect(),
        ),
    );
    let eval = EvalEnv {
        status,
        ..EvalEnv::new(&contexts)
    };
    let field_error = |field: String| {
        move |source| StepError::Expr {
            path: format!("{uses_path} (runs.{field} of the action)"),
            source,
        }
    };
    let mut env = Env::new();
    for (key, value) in &docker.env {
        env.insert(
            key.clone(),
            render(value, &eval).map_err(field_error(format!("env.{key}")))?,
        );
    }
    let (entrypoint, args) = match phase {
        StepPhase::Main => {
            let mut args = Vec::with_capacity(docker.args.len());
            for (position, arg) in docker.args.iter().enumerate() {
                args.push(render(arg, &eval).map_err(field_error(format!("args[{position}]")))?);
            }
            (docker.entrypoint.clone(), args)
        }
        StepPhase::Pre => (docker.pre_entrypoint.clone(), Vec::new()),
        StepPhase::Post => (docker.post_entrypoint.clone(), Vec::new()),
    };
    Ok((
        DockerRun {
            image,
            entrypoint,
            args,
        },
        env,
    ))
}

/// `INPUT_<NOMBRE>` con el nombre en mayúsculas y los espacios como `_`, como `@actions/core`.
fn input_variable(name: &str) -> String {
    format!("INPUT_{}", name.replace(' ', "_").to_ascii_uppercase())
}

fn warning(text: String) -> LogEntry {
    LogEntry::Annotation(Annotation::runner(AnnotationLevel::Warning, text))
}

/// Evalúa un `continue-on-error`.
fn flag(value: &BoolOrExpr, contexts: &Contexts, path: &str) -> Result<bool, StepError> {
    match value {
        BoolOrExpr::Literal(flag) => Ok(*flag),
        BoolOrExpr::Expr(text) => evaluate_value(text, &EvalEnv::new(contexts))
            .map(|value| value.is_truthy())
            .map_err(|source| StepError::Expr {
                path: path.to_owned(),
                source,
            }),
    }
}

/// Evalúa un `timeout-minutes`. Admite fracciones de minuto; cero, negativo o algo que no sea un
/// número es un error, no «sin límite».
fn minutes(
    value: Option<&NumberOrExpr>,
    contexts: &Contexts,
    path: &str,
) -> Result<Option<Duration>, StepError> {
    let (number, written) = match value {
        None => return Ok(None),
        Some(NumberOrExpr::Literal(number)) => (*number, number.to_string()),
        Some(NumberOrExpr::Expr(text)) => {
            let value = evaluate_value(text, &EvalEnv::new(contexts)).map_err(|source| {
                StepError::Expr {
                    path: path.to_owned(),
                    source,
                }
            })?;
            (value.to_number(), value.to_display_string())
        }
    };
    if !number.is_finite() || number <= 0.0 {
        return Err(StepError::InvalidTimeout {
            path: path.to_owned(),
            value: written,
        });
    }
    // `from_secs_f64` entra en pánico si no cabe; un workflow no puede tumbar el runner.
    Duration::try_from_secs_f64(number * 60.0)
        .map(Some)
        .map_err(|_| StepError::InvalidTimeout {
            path: path.to_owned(),
            value: written,
        })
}

/// `env` del workflow y, encima, el del job, con los contextos del job.
fn render_job_env(workflow_env: &Env, job: &Job, contexts: &Contexts) -> Result<Env, StepError> {
    let mut env = Env::new();
    render_env_layer(workflow_env, &mut env, contexts, None, |key| {
        format!("env.{key}")
    })?;
    render_env_layer(&job.env, &mut env, contexts, None, |key| {
        format!("jobs.{}.env.{key}", job.id)
    })?;
    Ok(env)
}

/// Evalúa una capa de `env` sobre lo acumulado: cada valor ve en `env` las capas anteriores.
fn render_env_layer(
    layer: &Env,
    env: &mut Env,
    contexts: &Contexts,
    hash_files: Option<HashFilesFn<'_>>,
    path: impl Fn(&str) -> String,
) -> Result<(), StepError> {
    if layer.is_empty() {
        return Ok(());
    }
    let mut layer_contexts = contexts.clone();
    layer_contexts.insert("env", env_value(env));
    let eval = EvalEnv {
        hash_files,
        ..EvalEnv::new(&layer_contexts)
    };
    let mut rendered = Vec::with_capacity(layer.len());
    for (key, value) in layer {
        let value = render(value, &eval).map_err(|source| StepError::Expr {
            path: path(key),
            source,
        })?;
        rendered.push((key.clone(), value));
    }
    env.extend(rendered);
    Ok(())
}

fn env_value(env: &Env) -> ExprValue {
    ExprValue::Object(
        env.iter()
            .map(|(key, value)| (key.clone(), ExprValue::string(value.clone())))
            .collect(),
    )
}

/// `working-directory` relativo al workspace, como en GitHub; una ruta absoluta se respeta.
fn resolve_working_directory(dir: &str) -> String {
    let dir = dir.trim();
    if dir.starts_with('/') {
        return dir.to_owned();
    }
    let relative = dir.trim_start_matches("./").trim_end_matches('/');
    if relative.is_empty() || relative == "." {
        WORKSPACE_DIR.to_owned()
    } else {
        format!("{WORKSPACE_DIR}/{relative}")
    }
}

fn runner_arch() -> &'static str {
    match std::env::consts::ARCH {
        "x86_64" => "X64",
        "aarch64" => "ARM64",
        "arm" => "ARM",
        "x86" => "X86",
        other => other,
    }
}

fn github_context(
    run: &RunInfo,
    job_id: &str,
    action: Option<&str>,
    composite: Option<&CompositeScope>,
    token: Option<&str>,
) -> ExprValue {
    let (action_path, action_repository, action_ref) = composite.map_or(("", "", ""), |scope| {
        (
            scope.action_path.as_str(),
            scope.repository.as_str(),
            scope.git_ref.as_str(),
        )
    });
    ExprValue::from(json!({
        "action": action.unwrap_or_default(),
        "action_path": action_path,
        "action_repository": action_repository,
        "action_ref": action_ref,
        "actor": run.actor,
        "triggering_actor": run.actor,
        "api_url": run.api_url(),
        "base_ref": run.base_ref.clone().unwrap_or_default(),
        "event": run.event,
        "event_name": run.event_name,
        "event_path": EVENT_PATH,
        "graphql_url": run.graphql_url(),
        "head_ref": run.head_ref.clone().unwrap_or_default(),
        "job": job_id,
        "ref": run.git_ref,
        "ref_name": run.ref_name(),
        "ref_type": run.ref_type(),
        "repository": run.repository,
        "repository_owner": run.repository_owner(),
        "run_id": run.run_id.to_string(),
        "run_number": run.run_number.to_string(),
        "run_attempt": run.run_attempt.to_string(),
        "server_url": run.server_url,
        "sha": run.sha,
        "token": token.unwrap_or_default(),
        "workflow": run.workflow,
        "workspace": WORKSPACE_DIR,
    }))
}

/// Decide con las entradas ya evaluadas (claves en minúsculas) de un `actions/checkout`.
fn checkout_decision(run: &RunInfo, inputs: &IndexMap<String, String>) -> CheckoutSkip {
    let token_needed = "it needs a token, and jobs run with `lcr run` have none";
    let mut blockers = Vec::new();
    for (key, value) in inputs {
        let value = value.trim();
        let same = match key.as_str() {
            "repository" => value.is_empty() || value.eq_ignore_ascii_case(&run.repository),
            "ref" => {
                value.is_empty()
                    || value == run.sha
                    || value == run.git_ref
                    || value == run.ref_name()
                    || (value.len() >= 7 && run.sha.starts_with(value))
            }
            "path" => matches!(value, "" | "." | "./") || value == WORKSPACE_DIR,
            key if CHECKOUT_SATISFIED_INPUTS.contains(&key) => true,
            // `lfs`, `submodules`, `sparse-checkout`, `filter`… solo valen si no piden nada.
            _ => matches!(value, "" | "false"),
        };
        if !same {
            blockers.push(format!("`{key}: {value}`"));
        }
    }
    if !blockers.is_empty() {
        return CheckoutSkip::Run {
            message: format!(
                "actions/checkout runs for real because of {}: the workspace only holds the                  local checkout of {}, and {token_needed}",
                blockers.join(", "),
                run.repository
            ),
        };
    }
    let short = run.sha.get(..7).unwrap_or(&run.sha);
    CheckoutSkip::Skip {
        outputs: IndexMap::from([
            ("ref".to_owned(), run.git_ref.clone()),
            ("commit".to_owned(), run.sha.clone()),
        ]),
        message: format!(
            "skipped: the workspace already holds the local checkout of {} at {short} (with              any uncommitted changes), so actions/checkout is not run; {token_needed}",
            run.repository
        ),
    }
}

fn runner_context() -> ExprValue {
    ExprValue::from(json!({
        "name": "lcr",
        "os": "Linux",
        "arch": runner_arch(),
        "temp": RUNNER_TEMP_DIR,
        "tool_cache": TOOL_CACHE_DIR,
        "environment": "self-hosted",
        "debug": "",
    }))
}

/// `inputs`: los de `workflow_dispatch` vienen en el evento; los que falten toman su `default`.
fn inputs_context(workflow: &Workflow, run: &RunInfo) -> ExprValue {
    let Some(filter) = workflow.on.get(&run.event_name) else {
        return ExprValue::Null;
    };
    if filter.inputs.is_empty() {
        return ExprValue::Null;
    }
    let given = run.event.get("inputs");
    let mut inputs = IndexMap::new();
    for (name, input) in &filter.inputs {
        let value = given
            .and_then(|given| given.get(name))
            .map(ExprValue::from)
            .or_else(|| input.default.clone().map(ExprValue::String))
            .unwrap_or(ExprValue::Null);
        // Los booleanos de `workflow_dispatch` son booleanos de verdad en `inputs`.
        let value = match (input.input_type.as_deref(), value) {
            (Some("boolean"), ExprValue::String(text)) => ExprValue::Bool(text == "true"),
            (_, value) => value,
        };
        inputs.insert(name.clone(), value);
    }
    ExprValue::Object(inputs)
}

fn strategy_context(
    job: &Job,
    matrix: Option<&MatrixPosition>,
    contexts: &Contexts,
) -> Result<ExprValue, StepError> {
    let (index, total) = matrix.map_or((0, 1), |position| (position.index, position.total));
    let settings = strategy_settings(job, contexts).map_err(|error| match error {
        PlanError::Expr { field, source, .. } => StepError::Expr {
            path: format!("jobs.{}.{field}", job.id),
            source,
        },
        PlanError::Invalid { field, message, .. } => StepError::Invalid {
            path: format!("jobs.{}.{field}", job.id),
            message,
        },
        other => StepError::Invalid {
            path: format!("jobs.{}.strategy", job.id),
            message: other.to_string(),
        },
    })?;
    // Sin `max-parallel`, GitHub pone el total de combinaciones; un job sin matriz, 1.
    let max_parallel = match (&job.strategy, settings.max_parallel) {
        (Some(_), Some(limit)) => limit,
        (Some(_), None) => total,
        (None, _) => 1,
    };
    Ok(ExprValue::Object(IndexMap::from([
        ("fail-fast".to_owned(), ExprValue::Bool(settings.fail_fast)),
        ("job-index".to_owned(), ExprValue::Number(index as f64)),
        ("job-total".to_owned(), ExprValue::Number(total as f64)),
        (
            "max-parallel".to_owned(),
            ExprValue::Number(max_parallel as f64),
        ),
    ])))
}

fn job_context(status: JobStatus) -> ExprValue {
    let status = match status {
        JobStatus::Success => "success",
        JobStatus::Failure => "failure",
        JobStatus::Cancelled => "cancelled",
        // Solo existe en el `if:` del job, antes de que haya `job.status`.
        JobStatus::Skipped => "skipped",
    };
    ExprValue::Object(IndexMap::from([(
        "status".to_owned(),
        ExprValue::string(status),
    )]))
}

#[cfg(test)]
mod tests {
    use super::*;
    use lcr_workflow::parse_workflow;

    fn run_info() -> RunInfo {
        RunInfo {
            repository: "juanmmm21/local-ci-runner".to_owned(),
            sha: "abc123".to_owned(),
            git_ref: "refs/heads/main".to_owned(),
            event_name: "push".to_owned(),
            event: json!({}),
            actor: "juanmmm21".to_owned(),
            workflow: "CI".to_owned(),
            run_id: 42,
            run_number: 7,
            run_attempt: 1,
            head_ref: None,
            base_ref: None,
            server_url: "https://github.com".to_owned(),
        }
    }

    fn job_env(yaml: &str, job: &str) -> JobEnvironment {
        let workflow = parse_workflow(yaml).expect("valid workflow");
        JobEnvironment::new(&workflow, job, None, &run_info(), &IndexMap::new())
            .expect("job environment")
    }

    fn prepare(env: &JobEnvironment, index: usize) -> PreparedStep {
        env.prepare_step(index, &StepsState::default(), JobStatus::Success)
            .expect("prepared step")
    }

    fn script(step: &PreparedStep) -> &str {
        step.script
            .as_ref()
            .map(|script| script.contents.as_str())
            .expect("a run step has a script")
    }

    const LAYERED: &str = r#"
on: push
env:
  LEVEL: workflow
  WF_ONLY: wf
jobs:
  build:
    runs-on: ubuntu-latest
    env:
      LEVEL: job
      FROM_WF: "seen ${{ env.WF_ONLY }}"
    steps:
      - run: echo "$LEVEL"
        env:
          LEVEL: step
          FROM_JOB: "${{ env.LEVEL }}"
      - id: second
        run: echo ${{ env.LEVEL }} ${{ github.ref_name }}
      - run: echo third
"#;

    #[test]
    fn env_is_layered_workflow_job_step() {
        let env = job_env(LAYERED, "build");
        let first = prepare(&env, 0);
        assert_eq!(first.env["LEVEL"], "step");
        assert_eq!(first.env["WF_ONLY"], "wf");
        assert_eq!(first.env["FROM_WF"], "seen wf");
        // El `env` de un paso ve el valor de la capa del job, no el suyo.
        assert_eq!(first.env["FROM_JOB"], "job");
        let second = prepare(&env, 1);
        assert_eq!(second.env["LEVEL"], "job");
        assert_eq!(script(&second), "echo job main");
    }

    #[test]
    fn default_variables_are_set_and_cannot_be_overridden() {
        let yaml = r#"
on: push
jobs:
  build:
    runs-on: ubuntu-latest
    env:
      CI: "false"
      GITHUB_SHA: fake
    steps:
      - run: "true"
"#;
        let step = prepare(&job_env(yaml, "build"), 0);
        assert_eq!(step.env["CI"], "false");
        assert_eq!(step.env["GITHUB_SHA"], "abc123");
        assert_eq!(step.env["GITHUB_REPOSITORY_OWNER"], "juanmmm21");
        assert_eq!(step.env["GITHUB_REF_NAME"], "main");
        assert_eq!(step.env["GITHUB_WORKSPACE"], WORKSPACE_DIR);
        assert_eq!(step.env["RUNNER_TEMP"], RUNNER_TEMP_DIR);
        assert_eq!(step.env["GITHUB_API_URL"], "https://api.github.com");
    }

    #[test]
    fn github_env_and_path_reach_the_following_steps() {
        let yaml = r#"
on: push
env:
  LEVEL: workflow
jobs:
  build:
    runs-on: ubuntu-latest
    env:
      JOB_ONLY: job
    steps:
      - run: echo one
      - run: echo ${{ env.FROM_FILE }}
        env:
          LEVEL: step
      - run: echo three
        env:
          PATH: /custom/bin
"#;
        let mut env = job_env(yaml, "build");
        let first = prepare(&env, 0);
        assert_eq!(
            first.env["GITHUB_ENV"],
            "/github/runner_temp/_runner_file_commands/0/env"
        );
        assert_eq!(
            first.env["GITHUB_STEP_SUMMARY"],
            "/github/runner_temp/_runner_file_commands/0/step_summary"
        );
        assert!(!first.env.contains_key("PATH"));

        env.set_image_path(Some("/usr/bin:/bin".to_owned()));
        env.apply_file_commands(&FileCommands {
            env: vec![
                ("FROM_FILE".to_owned(), "multi\nline".to_owned()),
                ("LEVEL".to_owned(), "file".to_owned()),
                ("GITHUB_SHA".to_owned(), "forged".to_owned()),
            ],
            path: vec!["/opt/a/bin".to_owned()],
            ..FileCommands::default()
        });
        env.apply_file_commands(&FileCommands {
            path: vec!["/opt/b/bin".to_owned()],
            ..FileCommands::default()
        });

        let second = prepare(&env, 1);
        assert_eq!(script(&second), "echo multi\nline");
        // `GITHUB_ENV` pisa al workflow; el `env` del paso pisa a `GITHUB_ENV`.
        assert_eq!(second.env["LEVEL"], "step");
        assert_eq!(second.env["JOB_ONLY"], "job");
        assert_eq!(second.env["GITHUB_SHA"], "abc123");
        assert_eq!(second.env["PATH"], "/opt/b/bin:/opt/a/bin:/usr/bin:/bin");
        assert_eq!(
            second.env["GITHUB_OUTPUT"],
            "/github/runner_temp/_runner_file_commands/1/output"
        );
        let third = prepare(&env, 2);
        assert_eq!(third.env["LEVEL"], "file");
        assert_eq!(third.env["PATH"], "/opt/b/bin:/opt/a/bin:/custom/bin");

        env.set_image_path(None);
        assert_eq!(
            prepare(&env, 0).env["PATH"],
            format!("/opt/b/bin:/opt/a/bin:{FALLBACK_PATH}")
        );
    }

    #[test]
    fn action_ids_number_the_unnamed_run_steps() {
        let env = job_env(LAYERED, "build");
        assert_eq!(prepare(&env, 0).action_id, "__run");
        assert_eq!(prepare(&env, 1).action_id, "second");
        assert_eq!(prepare(&env, 2).action_id, "__run_2");
        assert_eq!(prepare(&env, 2).env["GITHUB_ACTION"], "__run_2");
    }

    #[test]
    fn shell_and_working_directory_follow_defaults() {
        let yaml = r#"
on: push
defaults:
  run:
    shell: sh
    working-directory: app
jobs:
  build:
    runs-on: ubuntu-latest
    defaults:
      run:
        shell: bash
    steps:
      - run: "true"
      - run: "true"
        shell: python
        working-directory: ./tools/
      - run: "true"
        working-directory: /tmp
"#;
        let env = job_env(yaml, "build");
        let first = prepare(&env, 0);
        assert_eq!(first.argv[0], "bash");
        assert_eq!(
            first.script.as_ref().map(|script| script.path.as_str()),
            Some(format!("{RUNNER_TEMP_DIR}/step-0.sh").as_str())
        );
        assert_eq!(first.working_directory, format!("{WORKSPACE_DIR}/app"));
        let second = prepare(&env, 1);
        assert_eq!(
            second.argv,
            ["python".to_owned(), format!("{RUNNER_TEMP_DIR}/step-1.py")]
        );
        assert_eq!(second.working_directory, format!("{WORKSPACE_DIR}/tools"));
        assert_eq!(prepare(&env, 2).working_directory, "/tmp");
    }

    #[test]
    fn steps_job_and_matrix_contexts_are_visible() {
        let yaml = r#"
on: push
jobs:
  test:
    runs-on: ubuntu-latest
    strategy:
      matrix:
        python: ["3.12", "3.13"]
    steps:
      - run: >-
          echo ${{ matrix.python }} ${{ strategy.job-index }}/${{ strategy.job-total }}
          ${{ steps.build.outcome }} ${{ steps.build.outputs.version }} ${{ job.status }}
          ${{ runner.os }} ${{ secrets.MISSING }}.
"#;
        let workflow = parse_workflow(yaml).expect("valid");
        let position = MatrixPosition {
            combination: Combination::from([("python".to_owned(), json!("3.13"))]),
            index: 1,
            total: 2,
        };
        let env = JobEnvironment::new(
            &workflow,
            "test",
            Some(&position),
            &run_info(),
            &IndexMap::new(),
        )
        .expect("job environment");
        let mut steps = StepsState::default();
        steps.record(
            "build",
            StepRecord {
                outcome: StepConclusion::Failure,
                conclusion: StepConclusion::Success,
                outputs: IndexMap::from([("version".to_owned(), "1.2".to_owned())]),
            },
        );
        let step = env
            .prepare_step(0, &steps, JobStatus::Failure)
            .expect("prepared");
        assert_eq!(script(&step), "echo 3.13 1/2 failure 1.2 failure Linux .");
    }

    #[test]
    fn dispatch_inputs_take_defaults() {
        let yaml = r#"
on:
  workflow_dispatch:
    inputs:
      level:
        default: info
      dry:
        type: boolean
        default: "false"
jobs:
  go:
    runs-on: ubuntu-latest
    steps:
      - run: echo ${{ inputs.level }} ${{ inputs.dry }} ${{ inputs.dry == false }}
"#;
        let workflow = parse_workflow(yaml).expect("valid");
        let mut run = run_info();
        run.event_name = "workflow_dispatch".to_owned();
        run.event = json!({"inputs": {"level": "debug"}});
        let env = JobEnvironment::new(&workflow, "go", None, &run, &IndexMap::new())
            .expect("job environment");
        assert_eq!(script(&prepare(&env, 0)), "echo debug false true");
    }

    #[test]
    fn errors_carry_the_field_path() {
        let yaml = r#"
on: push
jobs:
  build:
    runs-on: ubuntu-latest
    steps:
      - run: "true"
      - uses: actions/checkout@v4
      - run: echo ${{ nope.value }}
      - run: "true"
        shell: cmd
      - run: "true"
        env:
          BROKEN: ${{ github.sha
"#;
        let env = job_env(yaml, "build");
        let error = |index| {
            env.prepare_step(index, &StepsState::default(), JobStatus::Success)
                .expect_err("should fail")
                .to_string()
        };
        assert!(error(1).starts_with("jobs.build.steps[1].uses: actions"));
        assert!(error(2).starts_with("jobs.build.steps[2].run: "));
        assert!(error(3).starts_with("jobs.build.steps[3].shell: `cmd`"));
        assert!(error(4).starts_with("jobs.build.steps[4].env.BROKEN: "));
        assert!(matches!(
            env.prepare_step(9, &StepsState::default(), JobStatus::Success),
            Err(StepError::NoSuchStep { index: 9, .. })
        ));
    }

    fn node_action(written: &str, sha: Option<&str>, manifest: &str) -> ResolvedAction {
        let container_dir = match sha {
            Some(sha) => format!("/github/actions/actions/checkout/{sha}"),
            None => format!("{WORKSPACE_DIR}/local"),
        };
        ResolvedAction::Manifest {
            written: written.to_owned(),
            sha: sha.map(str::to_owned),
            dir: std::path::PathBuf::from("/cache/checkout"),
            container_dir,
            mount: None,
            manifest: Box::new(lcr_workflow::parse_action(manifest).expect("action")),
        }
    }

    const SHA: &str = "11bd71901bbe5b1630ceea73d27597364c9af683";

    fn node(version: &str) -> NodeRuntime {
        NodeRuntime {
            path: "/opt/node/bin/node".to_owned(),
            version: version.to_owned(),
        }
    }

    #[test]
    fn uses_steps_say_what_their_action_is() {
        let yaml = r#"
on: push
jobs:
  build:
    runs-on: ubuntu-latest
    steps:
      - uses: actions/checkout@v4
      - uses: ./missing
      - uses: docker://alpine:3
      - uses: actions/checkout@v4
"#;
        let mut env = job_env(yaml, "build");
        let checkout = node_action(
            "actions/checkout@v4",
            Some(SHA),
            "runs:\n  using: node20\n  main: a.js\n",
        );
        env.set_action(0, Ok(checkout.clone()));
        env.set_action(1, Err("can't find `action.yml`".to_owned()));
        env.set_action(2, Ok(ResolvedAction::DockerImage("alpine:3".to_owned())));
        env.set_action(3, Ok(checkout));
        let error = |env: &JobEnvironment, index| {
            env.prepare_step(index, &StepsState::default(), JobStatus::Success)
                .expect_err("cannot run")
        };
        assert_eq!(
            error(&env, 0).to_string(),
            "jobs.build.steps[0].uses: `actions/checkout@v4` (11bd719) is a JavaScript action \
             (node20) and the job image has no `node` to run it"
        );
        assert!(matches!(error(&env, 0), StepError::Unsupported { .. }));
        assert_eq!(
            error(&env, 1),
            StepError::Action {
                path: "jobs.build.steps[1].uses".to_owned(),
                message: "can't find `action.yml`".to_owned()
            }
        );
        assert_eq!(
            prepare(&env, 2).docker.map(|docker| docker.image),
            Some(DockerStepImage::Registry("alpine:3".to_owned()))
        );

        env.set_node(Some(node("18.20.1")));
        assert!(
            error(&env, 0)
                .to_string()
                .ends_with("needs Node 20 or newer, but the job image has Node 18.20.1")
        );
        env.set_node(Some(node("24.23.0")));
        assert_eq!(prepare(&env, 0).action_id, "__actions_checkout");
        assert_eq!(prepare(&env, 3).action_id, "__actions_checkout_2");
    }

    const NODE_WORKFLOW: &str = r#"
on: push
env:
  INPUT_FROM_ENV: kept
jobs:
  build:
    runs-on: ubuntu-latest
    steps:
      - run: echo first
      - name: Check out
        uses: actions/checkout@v4
        with:
          fetch-depth: ${{ format('{0}', 2) }}
          Old Input: yes
          extra: 1
        env:
          STEP: on
      - uses: ./local
"#;

    const CHECKOUT: &str = r#"
inputs:
  token:
    default: ${{ github.repository }}-token
  fetch-depth:
    default: "1"
  old input:
    deprecationMessage: use fetch-depth
  ref:
    description: no default
runs:
  using: node20
  main: dist/index.js
  pre: ./dist/pre.js
  post: dist/post.js
  post-if: success()
"#;

    #[test]
    fn javascript_actions_run_with_inputs_and_action_variables() {
        let mut env = job_env(NODE_WORKFLOW, "build");
        env.set_node(Some(node("24.23.0")));
        env.set_action(
            1,
            Ok(node_action("actions/checkout@v4", Some(SHA), CHECKOUT)),
        );
        let step = prepare(&env, 1);
        let dir = format!("/github/actions/actions/checkout/{SHA}");
        assert_eq!(step.name, "Check out");
        assert_eq!(step.script, None);
        assert_eq!(
            step.argv,
            [
                "/opt/node/bin/node".to_owned(),
                format!("{dir}/dist/index.js")
            ]
        );
        assert_eq!(step.working_directory, WORKSPACE_DIR);
        assert_eq!(step.action_id, "__actions_checkout");
        assert_eq!(step.env["INPUT_FETCH-DEPTH"], "2");
        assert_eq!(step.env["INPUT_TOKEN"], "juanmmm21/local-ci-runner-token");
        assert_eq!(step.env["INPUT_OLD_INPUT"], "yes");
        assert_eq!(step.env["INPUT_EXTRA"], "1");
        assert!(!step.env.contains_key("INPUT_REF"));
        assert_eq!(step.env["INPUT_FROM_ENV"], "kept");
        assert_eq!(step.env["STEP"], "on");
        assert_eq!(step.env["GITHUB_ACTION_PATH"], dir);
        assert_eq!(step.env["GITHUB_ACTION_REPOSITORY"], "actions/checkout");
        assert_eq!(step.env["GITHUB_ACTION_REF"], "v4");
        let messages: Vec<String> = step
            .messages
            .iter()
            .map(|entry| match entry {
                LogEntry::Annotation(annotation) => annotation.message.clone(),
                other => format!("{other:?}"),
            })
            .collect();
        assert_eq!(
            messages,
            [
                "Input 'old input' has been deprecated with message: use fetch-depth",
                "Unexpected input(s) 'extra', valid inputs are ['token', 'fetch-depth', \
                 'old input', 'ref']"
            ]
        );
    }

    #[test]
    fn only_action_steps_see_the_results_service() {
        let runtime = ActionsRuntime {
            results_url: "http://172.17.0.1:4000/".to_owned(),
            token: "header.payload.signature".to_owned(),
        };
        let mut env = job_env(NODE_WORKFLOW, "build");
        env.set_node(Some(node("24.23.0")));
        env.set_action(
            1,
            Ok(node_action("actions/checkout@v4", Some(SHA), CHECKOUT)),
        );
        let without = prepare(&env, 1);
        assert!(!without.env.contains_key("ACTIONS_RUNTIME_TOKEN"));
        assert!(!without.env.contains_key("ACTIONS_RESULTS_URL"));

        env.set_actions_runtime(Some(runtime.clone()));
        let action = prepare(&env, 1);
        assert_eq!(action.env["ACTIONS_RUNTIME_TOKEN"], runtime.token);
        assert_eq!(action.env["ACTIONS_RESULTS_URL"], runtime.results_url);
        assert_eq!(action.env["ACTIONS_CACHE_SERVICE_V2"], "True");
        assert_eq!(action.env["ACTIONS_CACHE_URL"], runtime.results_url);
        // Como en el runner oficial, un `run` no recibe el token.
        let run = prepare(&env, 0);
        assert!(!run.env.contains_key("ACTIONS_RUNTIME_TOKEN"));

        let mut docker = docker_env();
        docker.set_actions_runtime(Some(runtime.clone()));
        for index in [1, 2] {
            let step = prepare(&docker, index);
            assert_eq!(step.env["ACTIONS_RUNTIME_TOKEN"], runtime.token);
            assert_eq!(step.env["ACTIONS_RESULTS_URL"], runtime.results_url);
        }
    }

    const CHECKOUTS: &str = r#"
on: push
jobs:
  build:
    runs-on: ubuntu-latest
    steps:
      - uses: actions/checkout@v4
      - uses: Actions/Checkout@v5
        with:
          fetch-depth: 0
          token: ${{ secrets.PAT }}
          persist-credentials: false
          repository: ${{ github.repository }}
          ref: ${{ github.sha }}
          path: .
          lfs: false
      - uses: actions/checkout@v4
        with:
          repository: juanmmm21/other
          path: other
          submodules: recursive
      - uses: actions/checkout@v4
        with:
          ref: ${{ matrix.missing.ref }}
      - uses: actions/setup-node@v4
      - run: echo hi
      - uses: actions/checkout/sub@v4
"#;

    fn checkout_skip(env: &JobEnvironment, index: usize) -> Option<CheckoutSkip> {
        env.checkout_skip(index, &StepsState::default(), JobStatus::Success)
            .expect("checkout decision")
    }

    #[test]
    fn the_local_checkout_skips_actions_checkout_of_the_same_repo_and_commit() {
        let mut env = job_env(CHECKOUTS, "build");
        // Sin `set_local_checkout`, todo corre como en GitHub.
        assert_eq!(checkout_skip(&env, 0), None);

        env.set_local_checkout(true);
        for index in [0, 1, 3] {
            let Some(CheckoutSkip::Skip { outputs, message }) = checkout_skip(&env, index) else {
                panic!("step {index} should be skipped");
            };
            assert_eq!(outputs["ref"], "refs/heads/main");
            assert_eq!(outputs["commit"], "abc123");
            assert!(
                message.contains("local checkout of juanmmm21/local-ci-runner at abc123"),
                "{message}"
            );
        }
        let Some(CheckoutSkip::Run { message }) = checkout_skip(&env, 2) else {
            panic!("another repo is checked out for real");
        };
        assert!(
            message.starts_with(
                "actions/checkout runs for real because of `repository: juanmmm21/other`, \
                 `path: other`, `submodules: recursive`:"
            ),
            "{message}"
        );
        // Lo que no es `actions/checkout` (o es una subcarpeta suya) no se toca.
        for index in [4, 5, 6] {
            assert_eq!(checkout_skip(&env, index), None, "step {index}");
        }

        // Con token propio (la GitHub App, Fase 5) el checkout se corre de verdad.
        env.set_github_token(Some("ghs_job".to_owned()))
            .expect("env");
        assert_eq!(checkout_skip(&env, 0), None);
    }

    #[test]
    fn checkout_refs_match_by_sha_prefix_ref_or_branch_name() {
        let run = RunInfo {
            sha: "0123456789abcdef0123456789abcdef01234567".to_owned(),
            ..run_info()
        };
        for value in [
            "0123456",
            "0123456789abcdef0123456789abcdef01234567",
            "main",
            "refs/heads/main",
        ] {
            let inputs = IndexMap::from([("ref".to_owned(), value.to_owned())]);
            assert!(
                matches!(checkout_decision(&run, &inputs), CheckoutSkip::Skip { .. }),
                "{value}"
            );
        }
        for value in ["012345", "develop", "v1.0.0", "fedcba9"] {
            let inputs = IndexMap::from([("ref".to_owned(), value.to_owned())]);
            assert!(
                matches!(checkout_decision(&run, &inputs), CheckoutSkip::Run { .. }),
                "{value}"
            );
        }
    }

    #[test]
    fn the_job_token_is_github_token_and_secrets_github_token() {
        const TOKEN_WORKFLOW: &str = r#"
on: push
jobs:
  build:
    runs-on: ubuntu-latest
    steps:
      - run: echo "[${{ github.token }}] [${{ secrets.GITHUB_TOKEN }}]"
        env:
          GH_TOKEN: ${{ github.token }}
"#;
        let mut env = job_env(TOKEN_WORKFLOW, "build");
        // Sin token, las dos expresiones valen cadena vacía, como un secreto que no existe.
        let without = prepare(&env, 0);
        assert_eq!(script(&without), "echo \"[] []\"");
        assert_eq!(without.env["GH_TOKEN"], "");

        env.set_github_token(Some("ghs_job".to_owned()))
            .expect("env");
        assert_eq!(env.github_token(), Some("ghs_job"));
        let with = prepare(&env, 0);
        assert_eq!(script(&with), "echo \"[ghs_job] [ghs_job]\"");
        assert_eq!(with.env["GH_TOKEN"], "ghs_job");
        // Como en el runner oficial, solo llega a los pasos que lo piden.
        assert!(!with.env.contains_key("GITHUB_TOKEN"));

        env.set_github_token(Some(String::new())).expect("env");
        assert_eq!(env.github_token(), None);
        assert_eq!(script(&prepare(&env, 0)), "echo \"[] []\"");
    }

    #[test]
    fn repository_secrets_sit_next_to_the_token_and_are_all_masked() {
        const SECRETS_WORKFLOW: &str = r#"
on: push
jobs:
  build:
    runs-on: ubuntu-latest
    steps:
      - run: echo "[${{ secrets.api_token }}] [${{ secrets.GITHUB_TOKEN }}] [${{ secrets.MISSING }}]"
        env:
          API: ${{ secrets.API_TOKEN }}
"#;
        let mut env = job_env(SECRETS_WORKFLOW, "build");
        env.set_secrets(IndexMap::from([
            ("API_TOKEN".to_owned(), "s3cr3t".to_owned()),
            ("EMPTY".to_owned(), String::new()),
        ]))
        .expect("env");
        // El orden de las llamadas da igual: el token no borra los secretos ni al revés.
        env.set_github_token(Some("ghs_job".to_owned()))
            .expect("env");
        let prepared = prepare(&env, 0);
        assert_eq!(script(&prepared), "echo \"[s3cr3t] [ghs_job] []\"");
        assert_eq!(prepared.env["API"], "s3cr3t");
        assert!(!prepared.env.contains_key("API_TOKEN"));
        assert_eq!(
            env.secret_values().collect::<Vec<_>>(),
            ["ghs_job", "s3cr3t"]
        );

        env.set_secrets(IndexMap::new()).expect("env");
        assert_eq!(script(&prepare(&env, 0)), "echo \"[] [ghs_job] []\"");
        assert_eq!(env.secret_values().collect::<Vec<_>>(), ["ghs_job"]);
    }

    #[test]
    fn workflow_and_job_env_see_the_secrets_and_the_token() {
        // Regresión: el deploy de mrtz.app (portfolio, run #12) pasaba el token de Cloudflare por
        // el `env` del job y su `if: env.X != ''` salía siempre falso, porque ese `env` se
        // evaluaba antes de que llegaran los secretos.
        const DEPLOY_WORKFLOW: &str = r#"
on: push
env:
  GH_TOKEN: ${{ secrets.GITHUB_TOKEN }}
jobs:
  build:
    runs-on: ubuntu-latest
    env:
      TOK: ${{ secrets.TOK }}
      BOTH: ${{ env.GH_TOKEN }}-${{ github.token }}
    steps:
      - if: env.TOK != ''
        run: echo "${#TOK}"
"#;
        let mut env = job_env(DEPLOY_WORKFLOW, "build");
        let steps = StepsState::default();
        assert!(
            !env.step_condition(0, &steps, JobStatus::Success)
                .expect("if")
        );

        env.set_secrets(IndexMap::from([("TOK".to_owned(), "cf_token".to_owned())]))
            .expect("env");
        env.set_github_token(Some("ghs_job".to_owned()))
            .expect("env");
        assert!(
            env.step_condition(0, &steps, JobStatus::Success)
                .expect("if")
        );
        let prepared = prepare(&env, 0);
        assert_eq!(prepared.env["TOK"], "cf_token");
        assert_eq!(prepared.env["GH_TOKEN"], "ghs_job");
        assert_eq!(prepared.env["BOTH"], "ghs_job-ghs_job");

        // Quitarlos también se ve en el `env`, no se queda el valor de antes.
        env.set_secrets(IndexMap::new()).expect("env");
        assert_eq!(prepare(&env, 0).env["TOK"], "");
    }

    #[test]
    fn pre_and_post_get_their_own_slot_name_and_state() {
        let mut env = job_env(NODE_WORKFLOW, "build");
        env.set_node(Some(node("24.23.0")));
        env.set_action(
            1,
            Ok(node_action("actions/checkout@v4", Some(SHA), CHECKOUT)),
        );
        env.set_action(
            2,
            Ok(node_action(
                "./local",
                None,
                &CHECKOUT.replace("  pre: ./dist/pre.js\n", ""),
            )),
        );
        assert!(env.has_phase(1, StepPhase::Pre));
        assert!(env.has_phase(1, StepPhase::Post));
        assert!(!env.has_phase(0, StepPhase::Post));
        // Las locales no tienen `pre` aunque lo declaren: no existen al empezar el job.
        assert!(!env.has_phase(2, StepPhase::Pre));
        assert!(env.has_phase(2, StepPhase::Post));

        let state = Env::from_iter([("isPost".to_owned(), "true".to_owned())]);
        let prepare_phase = |phase| {
            env.prepare(1, phase, &StepsState::default(), JobStatus::Success, &state)
                .expect("prepared")
        };
        let pre = prepare_phase(StepPhase::Pre);
        let post = prepare_phase(StepPhase::Post);
        assert_eq!(pre.name, "Pre Check out");
        assert_eq!(post.name, "Post Check out");
        assert!(pre.argv[1].ends_with("/dist/pre.js") && !pre.argv[1].contains("/./"));
        assert!(post.argv[1].ends_with("/dist/post.js"));
        assert_eq!((pre.slot, post.slot), (4, 7));
        assert_eq!(post.env["STATE_isPost"], "true");
        assert_eq!(
            post.env["GITHUB_OUTPUT"],
            "/github/runner_temp/_runner_file_commands/7/output"
        );
        assert!(matches!(
            env.prepare(
                0,
                StepPhase::Post,
                &StepsState::default(),
                JobStatus::Success,
                &state
            ),
            Err(StepError::NoSuchStep { .. })
        ));

        let condition = |phase, status| {
            env.phase_condition(1, phase, &StepsState::default(), status)
                .expect("condition")
        };
        // `pre-if` no está: `always()`. `post-if: success()`.
        assert!(condition(StepPhase::Pre, JobStatus::Failure));
        assert!(condition(StepPhase::Post, JobStatus::Success));
        assert!(!condition(StepPhase::Post, JobStatus::Failure));
    }

    #[test]
    fn node_runtime_is_read_from_the_probe_output() {
        let runtime = NodeRuntime::parse("/usr/bin/node\nv24.23.0\n").expect("node");
        assert_eq!(runtime.path, "/usr/bin/node");
        assert_eq!(runtime.major(), Some(24));
        assert_eq!(NodeRuntime::parse(""), None);
        assert_eq!(NodeRuntime::parse("node\nv24.0.0"), None);
        assert_eq!(NodeRuntime::parse("/usr/bin/node\nnot a version"), None);
    }

    #[test]
    fn needs_node_only_with_javascript_or_local_actions() {
        let mut env = job_env(NODE_WORKFLOW, "build");
        let docker_only = job_env(
            "on: push\njobs:\n  b:\n    runs-on: ubuntu-latest\n    steps:\n      - run: x\n",
            "b",
        );
        assert!(!docker_only.needs_node());
        // El paso local basta para necesitarlo.
        assert!(env.needs_node());
        env.set_action(
            1,
            Ok(node_action("actions/checkout@v4", Some(SHA), CHECKOUT)),
        );
        assert!(env.needs_node());
    }

    #[test]
    fn reusable_and_unknown_jobs_are_rejected() {
        let yaml = r#"
on: push
jobs:
  call:
    uses: juanmmm21/shared/.github/workflows/ci.yml@main
"#;
        let workflow = parse_workflow(yaml).expect("valid");
        let new = |job| JobEnvironment::new(&workflow, job, None, &run_info(), &IndexMap::new());
        assert!(matches!(new("call"), Err(StepError::Unsupported { .. })));
        assert!(matches!(new("missing"), Err(StepError::UnknownJob(_))));
    }

    const CONTROL: &str = r#"
on: push
env:
  SLOW: "2"
jobs:
  build:
    runs-on: ubuntu-latest
    timeout-minutes: ${{ env.SLOW }}
    continue-on-error: ${{ github.ref_name != 'main' }}
    outputs:
      version: ${{ steps.meta.outputs.version }}
      status: ${{ job.status }}
      broken: ${{ fromJSON('{') }}
    steps:
      - id: meta
        run: echo meta
      - if: failure()
        run: echo only on failure
      - if: env.FROM_FILE == 'yes'
        env:
          FROM_FILE: "no"
        run: echo sees GITHUB_ENV, not its own env
      - if: steps.meta.outcome == 'success'
        continue-on-error: true
        timeout-minutes: 0.5
        run: echo tolerated
      - timeout-minutes: 0
        run: echo bad timeout
      - if: ${{ nope.value }}
        timeout-minutes: ${{ env.MISSING }}
        run: echo bad expressions
  plain:
    runs-on: ubuntu-latest
    if: github.event_name == 'pull_request'
    steps:
      - run: echo plain
"#;

    fn meta_succeeded() -> StepsState {
        let mut steps = StepsState::default();
        steps.record(
            "meta",
            StepRecord {
                outcome: StepConclusion::Success,
                conclusion: StepConclusion::Success,
                outputs: IndexMap::from([("version".to_owned(), "1.2.3".to_owned())]),
            },
        );
        steps
    }

    #[test]
    fn step_conditions_use_status_steps_and_visible_env() {
        let mut env = job_env(CONTROL, "build");
        let steps = meta_succeeded();
        assert!(
            env.step_condition(0, &steps, JobStatus::Success)
                .expect("if")
        );
        assert!(
            !env.step_condition(0, &steps, JobStatus::Failure)
                .expect("if")
        );
        assert!(
            !env.step_condition(1, &steps, JobStatus::Success)
                .expect("if")
        );
        assert!(
            env.step_condition(1, &steps, JobStatus::Failure)
                .expect("if")
        );
        assert!(
            !env.step_condition(2, &steps, JobStatus::Success)
                .expect("if")
        );
        let mut commands = FileCommands::default();
        commands
            .env
            .push(("FROM_FILE".to_owned(), "yes".to_owned()));
        env.apply_file_commands(&commands);
        assert!(
            env.step_condition(2, &steps, JobStatus::Success)
                .expect("if")
        );
        assert!(
            env.step_condition(3, &steps, JobStatus::Success)
                .expect("if")
        );
        assert!(
            !env.step_condition(3, &StepsState::default(), JobStatus::Success)
                .expect("if")
        );
        let error = env
            .step_condition(5, &steps, JobStatus::Success)
            .expect_err("unknown context");
        assert!(error.to_string().starts_with("jobs.build.steps[5].if:"));
    }

    #[test]
    fn step_continue_on_error_and_timeouts() {
        let env = job_env(CONTROL, "build");
        let steps = StepsState::default();
        let status = JobStatus::Success;
        assert!(!env.step_continue_on_error(0, &steps, status).expect("flag"));
        assert!(env.step_continue_on_error(3, &steps, status).expect("flag"));
        assert_eq!(env.step_timeout(0, &steps, status).expect("none"), None);
        assert_eq!(
            env.step_timeout(3, &steps, status).expect("half minute"),
            Some(Duration::from_secs(30))
        );
        assert_eq!(
            env.step_timeout(4, &steps, status),
            Err(StepError::InvalidTimeout {
                path: "jobs.build.steps[4].timeout-minutes".to_owned(),
                value: "0".to_owned(),
            })
        );
        // Una variable que no existe vale cadena vacía, que como número es 0: error, no «sin
        // límite».
        assert!(matches!(
            env.step_timeout(5, &steps, status),
            Err(StepError::InvalidTimeout { .. })
        ));
        assert!(matches!(
            env.step_timeout(9, &steps, status),
            Err(StepError::NoSuchStep { index: 9, .. })
        ));
    }

    #[test]
    fn job_condition_timeout_and_continue_on_error() {
        let build = job_env(CONTROL, "build");
        assert!(build.job_condition().expect("no if"));
        assert_eq!(
            build.job_timeout().expect("timeout"),
            Duration::from_secs(120)
        );
        assert!(!build.job_continue_on_error().expect("flag"));
        let plain = job_env(CONTROL, "plain");
        assert!(!plain.job_condition().expect("if"));
        assert_eq!(plain.job_timeout().expect("default"), DEFAULT_JOB_TIMEOUT);
    }

    #[test]
    fn needs_reach_the_job_env_its_steps_and_its_if() {
        use lcr_workflow::needs::{NeedOutcome, NeedResult};
        let workflow = parse_workflow(
            r#"
on: push
jobs:
  build:
    runs-on: ubuntu-latest
    steps: [{ run: "true" }]
  deploy:
    needs: build
    if: failure()
    runs-on: ubuntu-latest
    env:
      VERSION: ${{ needs.build.outputs.version }}
    steps:
      - run: echo "${{ needs.build.result }}"
"#,
        )
        .expect("valid workflow");
        let mut needs = Needs {
            direct: IndexMap::from([(
                "build".to_owned(),
                NeedOutcome {
                    result: NeedResult::Failure,
                    outputs: IndexMap::from([("version".to_owned(), "2.0.0".to_owned())]),
                },
            )]),
            status: JobStatus::Failure,
        };
        let env = JobEnvironment::with_needs(
            &workflow,
            "deploy",
            None,
            &run_info(),
            &IndexMap::new(),
            &needs,
        )
        .expect("job environment");
        assert!(env.job_condition().expect("if"));
        let step = prepare(&env, 0);
        assert_eq!(step.env["VERSION"], "2.0.0");
        assert!(script(&step).contains("echo \"failure\""));

        needs.status = JobStatus::Skipped;
        let skipped = JobEnvironment::with_needs(
            &workflow,
            "deploy",
            None,
            &run_info(),
            &IndexMap::new(),
            &needs,
        )
        .expect("job environment");
        assert!(!skipped.job_condition().expect("if"));
    }

    #[test]
    fn job_outputs_are_rendered_and_bad_ones_reported() {
        let env = job_env(CONTROL, "build");
        let (outputs, errors) = env.job_outputs(&meta_succeeded(), JobStatus::Failure);
        assert_eq!(outputs["version"], "1.2.3");
        assert_eq!(outputs["status"], "failure");
        assert!(!outputs.contains_key("broken"));
        assert_eq!(errors.len(), 1);
        assert!(
            errors[0]
                .to_string()
                .starts_with("jobs.build.outputs.broken:")
        );
    }

    const COMPOSITE_WORKFLOW: &str = r#"
on: push
env:
  LEVEL: workflow
jobs:
  build:
    runs-on: ubuntu-latest
    defaults:
      run:
        shell: python
        working-directory: sub
    steps:
      - run: echo first
      - id: setup
        name: Set up ${{ github.actor }}
        uses: owner/setup@v2
        with:
          version: "1.${{ 2 }}"
          extra: yes
        env:
          LEVEL: outer-step
          OUTER: kept
"#;

    const SETUP: &str = r#"
inputs:
  version:
    required: true
  flavor:
    default: ${{ github.repository }}-plain
outputs:
  installed:
    value: ${{ steps.install.outputs.path }}@${{ inputs.version }}
  broken:
    value: ${{ fromJSON('nope') }}
runs:
  using: composite
  steps:
    - id: install
      run: echo ${{ inputs.version }} ${{ inputs.FLAVOR }} ${{ github.action_path }} $LEVEL
      shell: bash
      env:
        LEVEL: inner-${{ env.LEVEL }}
    - uses: owner/nested@v1
    - run: echo ${{ secrets.TOKEN }}
      shell: bash
"#;

    fn composite_action(written: &str, sha: &str, manifest: &str) -> ResolvedAction {
        ResolvedAction::Manifest {
            written: written.to_owned(),
            sha: Some(sha.to_owned()),
            dir: std::path::PathBuf::from("/cache/setup"),
            container_dir: format!("/github/actions/owner/setup/{sha}"),
            mount: Some(ReadOnlyMount {
                source: std::path::PathBuf::from("/cache/setup"),
                target: format!("/github/actions/owner/setup/{sha}"),
            }),
            manifest: Box::new(lcr_workflow::parse_action(manifest).expect("action")),
        }
    }

    fn composite_env() -> JobEnvironment {
        let mut env = job_env(COMPOSITE_WORKFLOW, "build");
        env.set_action(1, Ok(composite_action("owner/setup@v2", SHA, SETUP)));
        env.set_nested_action(
            &[1, 1],
            Ok(node_action(
                "owner/nested@v1",
                Some(SHA),
                "runs:\n  using: node20\n  main: a.js\n  post: b.js\n",
            )),
        );
        env
    }

    #[test]
    fn composite_steps_get_inputs_scope_env_and_their_own_paths() {
        let mut env = composite_env();
        assert!(env.composite_action(1).is_some());
        assert!(env.composite_action(0).is_none());
        assert!(env.needs_node());
        env.apply_file_commands(&FileCommands {
            env: vec![
                ("LEVEL".to_owned(), "file".to_owned()),
                ("FROM_FILE".to_owned(), "yes".to_owned()),
            ],
            ..FileCommands::default()
        });
        let entered = env
            .enter_composite(1, &StepsState::default(), JobStatus::Success, 100)
            .expect("composite");
        assert_eq!(entered.name, "Set up juanmmm21");
        // `extra` no la declara la acción: se pasa igual, con aviso.
        assert_eq!(entered.messages.len(), 1);
        let inner = entered.environment;
        assert!(inner.is_composite_scope());
        assert_eq!(inner.slot_count(), 9);

        let step = prepare(&inner, 0);
        assert_eq!(step.slot, 100);
        assert_eq!(
            script(&step),
            format!(
                "echo 1.2 juanmmm21/local-ci-runner-plain /github/actions/owner/setup/{SHA} $LEVEL"
            )
        );
        // El `env` del paso de fuera pisa a `GITHUB_ENV`, y el del paso de dentro a ése.
        assert_eq!(step.env["LEVEL"], "inner-outer-step");
        assert_eq!(step.env["OUTER"], "kept");
        assert_eq!(step.env["FROM_FILE"], "yes");
        assert_eq!(
            step.env["GITHUB_ACTION_PATH"],
            format!("/github/actions/owner/setup/{SHA}")
        );
        assert_eq!(step.env["GITHUB_ACTION_REPOSITORY"], "owner/setup");
        assert_eq!(step.env["GITHUB_ACTION_REF"], "v2");
        // `defaults.run` del job no llega dentro: el `shell` es el del paso y el directorio,
        // el workspace.
        assert_eq!(step.argv[0], "bash");
        assert_eq!(step.working_directory, WORKSPACE_DIR);

        // La de JavaScript de dentro, cargada en el «Set up job», con su `post`.
        assert!(inner.has_phase(1, StepPhase::Post));
        // El job monta la compuesta (la de dentro, en esta prueba, no trae montaje).
        assert!(inner.action_mounts().is_empty());
        assert_eq!(env.action_mounts().len(), 1);

        // Dentro de una compuesta no hay `secrets`, como en GitHub.
        let error = inner
            .prepare_step(2, &StepsState::default(), JobStatus::Success)
            .expect_err("no secrets");
        assert!(
            error
                .to_string()
                .starts_with("jobs.build.steps[1].uses → runs.steps[2].run:"),
            "{error}"
        );
    }

    #[test]
    fn composite_outputs_come_from_its_own_steps() {
        let env = composite_env();
        let inner = env
            .enter_composite(1, &StepsState::default(), JobStatus::Success, 6)
            .expect("composite")
            .environment;
        let mut steps = StepsState::default();
        steps.record(
            "install",
            StepRecord {
                outcome: StepConclusion::Success,
                conclusion: StepConclusion::Success,
                outputs: IndexMap::from([("path".to_owned(), "/opt/tool".to_owned())]),
            },
        );
        let (outputs, errors) = inner.composite_outputs(&steps, JobStatus::Success);
        assert_eq!(outputs["installed"], "/opt/tool@1.2");
        assert!(!outputs.contains_key("broken"));
        assert_eq!(errors.len(), 1);
        assert!(
            errors[0]
                .to_string()
                .starts_with("jobs.build.steps[1].uses (outputs.broken.value of the action):")
        );
        // El job no tiene salidas de acción.
        assert!(
            env.composite_outputs(&steps, JobStatus::Success)
                .0
                .is_empty()
        );
    }

    #[test]
    fn composites_nest_at_most_ten_levels() {
        let yaml = "on: push\njobs:\n  build:\n    runs-on: ubuntu-latest\n    steps:\n      - uses: ./deep\n";
        let deep = "runs:\n  using: composite\n  steps:\n    - uses: ./deep\n";
        let local = ResolvedAction::Manifest {
            written: "./deep".to_owned(),
            sha: None,
            dir: std::path::PathBuf::from("/work/deep"),
            container_dir: format!("{WORKSPACE_DIR}/deep"),
            mount: None,
            manifest: Box::new(lcr_workflow::parse_action(deep).expect("action")),
        };
        let mut env = job_env(yaml, "build");
        for level in 1..=MAX_COMPOSITE_DEPTH {
            env.set_action(0, Ok(local.clone()));
            env = env
                .enter_composite(0, &StepsState::default(), JobStatus::Success, level * 3)
                .unwrap_or_else(|error| panic!("level {level}: {error}"))
                .environment;
        }
        env.set_action(0, Ok(local));
        let error = env
            .enter_composite(0, &StepsState::default(), JobStatus::Success, 99)
            .expect_err("too deep");
        assert!(
            error
                .to_string()
                .contains("nested more than 10 levels deep")
        );
    }

    const DOCKER_WORKFLOW: &str = r#"
on: push
env:
  FROM_WORKFLOW: w
jobs:
  build:
    runs-on: ubuntu-latest
    steps:
      - run: echo first
      - id: lint
        uses: owner/linter@v1
        with:
          level: ${{ format('{0}', 'strict') }}
        env:
          STEP: on
      - uses: docker://alpine:3
        with:
          entrypoint: /bin/sh
          args: -c "echo hello world"
          extra: x
      - uses: ./local-docker
"#;

    const LINTER: &str = r#"
inputs:
  level:
    default: normal
  color:
    default: auto
runs:
  using: docker
  image: docker/Dockerfile
  env:
    LINT_LEVEL: ${{ inputs.level }}
    STEP: overridden
  entrypoint: /entry.sh
  args:
    - --level=${{ inputs.level }}
    - ${{ inputs.color }}
  pre-entrypoint: /pre.sh
  post-entrypoint: /post.sh
  post-if: failure()
"#;

    fn docker_env() -> JobEnvironment {
        let mut env = job_env(DOCKER_WORKFLOW, "build");
        env.set_action(1, Ok(node_action("owner/linter@v1", Some(SHA), LINTER)));
        env.set_action(2, Ok(ResolvedAction::DockerImage("alpine:3".to_owned())));
        env.set_image_path(Some("/usr/bin:/bin".to_owned()));
        env.apply_file_commands(&FileCommands {
            env: [("FROM_FILE".to_owned(), "f".to_owned())]
                .into_iter()
                .collect(),
            path: vec!["/opt/tool/bin".to_owned()],
            ..FileCommands::default()
        });
        env
    }

    #[test]
    fn docker_actions_get_their_image_entrypoint_args_and_env() {
        let env = docker_env();
        let step = prepare(&env, 1);
        let docker = step.docker.clone().expect("docker step");
        assert_eq!(
            docker.image,
            DockerStepImage::Build {
                context: std::path::PathBuf::from("/cache/checkout/docker"),
                dockerfile: "Dockerfile".to_owned(),
                tag: docker.image.reference().to_owned(),
                reuse: true,
            }
        );
        assert_eq!(docker.entrypoint.as_deref(), Some("/entry.sh"));
        assert_eq!(docker.args, ["--level=strict", "auto"]);
        assert!(step.script.is_none() && step.argv.is_empty());
        assert_eq!(step.working_directory, WORKSPACE_DIR);
        let var = |key: &str| step.env.get(key).map(String::as_str);
        assert_eq!(var("INPUT_LEVEL"), Some("strict"));
        assert_eq!(var("INPUT_COLOR"), Some("auto"));
        assert_eq!(var("LINT_LEVEL"), Some("strict"));
        // `runs.env` pisa el `env` del paso; workflow y `GITHUB_ENV` llegan igual.
        assert_eq!(var("STEP"), Some("overridden"));
        assert_eq!(var("FROM_WORKFLOW"), Some("w"));
        assert_eq!(var("FROM_FILE"), Some("f"));
        // El `PATH` del job (con `GITHUB_PATH`) no sirve dentro de otra imagen.
        assert_eq!(var("PATH"), None);
        assert_eq!(var("HOME"), Some(ACTION_HOME_DIR));
        assert_eq!(var("GITHUB_ACTION"), Some("lint"));
        assert_eq!(var("GITHUB_ACTION_REPOSITORY"), Some("owner/linter"));
        assert_eq!(var("GITHUB_ACTION_REF"), Some("v1"));
        assert_eq!(var("GITHUB_WORKSPACE"), Some(WORKSPACE_DIR));
        assert!(var("GITHUB_OUTPUT").is_some_and(|path| path.starts_with(RUNNER_TEMP_DIR)));
    }

    #[test]
    fn docker_scheme_steps_take_args_and_entrypoint_from_with() {
        let env = docker_env();
        let step = prepare(&env, 2);
        let docker = step.docker.clone().expect("docker step");
        assert_eq!(
            docker.image,
            DockerStepImage::Registry("alpine:3".to_owned())
        );
        assert_eq!(docker.entrypoint.as_deref(), Some("/bin/sh"));
        assert_eq!(docker.args, ["-c", "echo hello world"]);
        assert_eq!(step.env.get("INPUT_EXTRA").map(String::as_str), Some("x"));
        assert_eq!(
            step.env.get("INPUT_ARGS").map(String::as_str),
            Some(r#"-c "echo hello world""#)
        );
        assert!(
            step.messages.is_empty(),
            "no manifest, no unexpected inputs"
        );
        assert_eq!(
            step.env.get("GITHUB_ACTION").map(String::as_str),
            Some("__docker_alpine_3")
        );
    }

    #[test]
    fn docker_pre_and_post_entrypoints_run_without_args() {
        let env = docker_env();
        assert!(env.has_phase(1, StepPhase::Pre));
        assert!(env.has_phase(1, StepPhase::Post));
        assert!(!env.has_phase(2, StepPhase::Pre));
        assert!(!env.has_phase(2, StepPhase::Post));
        let state: Env = [("started".to_owned(), "1".to_owned())]
            .into_iter()
            .collect();
        let steps = StepsState::default();
        for (phase, entrypoint) in [(StepPhase::Pre, "/pre.sh"), (StepPhase::Post, "/post.sh")] {
            let step = env
                .prepare(1, phase, &steps, JobStatus::Success, &state)
                .expect("phase");
            let docker = step.docker.expect("docker step");
            assert_eq!(docker.entrypoint.as_deref(), Some(entrypoint));
            assert!(docker.args.is_empty());
            assert_eq!(step.env.get("STATE_started").map(String::as_str), Some("1"));
            assert_ne!(step.slot, 1);
        }
        assert!(
            env.phase_condition(1, StepPhase::Pre, &steps, JobStatus::Success)
                .expect("pre-if")
        );
        assert!(
            !env.phase_condition(1, StepPhase::Post, &steps, JobStatus::Success)
                .expect("post-if")
        );
        assert!(
            env.phase_condition(1, StepPhase::Post, &steps, JobStatus::Failure)
                .expect("post-if")
        );
    }

    #[test]
    fn docker_images_are_listed_once_and_local_builds_wait_for_their_step() {
        let mut env = docker_env();
        let local = r#"
runs:
  using: docker
  image: Dockerfile
"#;
        env.set_action(3, Ok(node_action("./local-docker", None, local)));
        let images = env.docker_images();
        assert_eq!(images.len(), 2);
        assert_eq!(images[0].0, "owner/linter@v1");
        assert!(images[0].1.reference().starts_with("lcr-action:remote-"));
        assert_eq!(
            images[1],
            (
                "docker://alpine:3".to_owned(),
                DockerStepImage::Registry("alpine:3".to_owned())
            )
        );
        let docker = prepare(&env, 3).docker.expect("docker step");
        assert!(matches!(
            docker.image,
            DockerStepImage::Build { reuse: false, .. }
        ));
        assert_eq!(docker.entrypoint, None);
        assert!(docker.args.is_empty());
    }

    #[test]
    fn docker_actions_with_a_dockerfile_outside_fail_with_the_field_path() {
        let mut env = docker_env();
        let outside = "runs:\n  using: docker\n  image: ../Dockerfile\n";
        env.set_action(3, Ok(node_action("./local-docker", None, outside)));
        let error = env
            .prepare_step(3, &StepsState::default(), JobStatus::Success)
            .expect_err("outside");
        assert!(
            matches!(&error, StepError::Action { path, .. } if path == "jobs.build.steps[3].uses")
        );
        assert!(
            error
                .to_string()
                .contains("`../Dockerfile` is not a Dockerfile inside the action")
        );
    }
}
