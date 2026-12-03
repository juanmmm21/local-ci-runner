//! Preparación de los pasos `run` de un job: contextos de expresiones, entorno por capas,
//! `shell` y directorio de trabajo.
//!
//! Todo aquí es puro (no toca Docker): de un workflow, un job y los datos de la ejecución sale,
//! para cada paso, la orden exacta que hay que lanzar en el contenedor.

use std::time::Duration;

use indexmap::IndexMap;
use lcr_workflow::expr::{
    Contexts, EvalEnv, ExprError, ExprValue, JobStatus, evaluate_condition, evaluate_value, render,
};
use lcr_workflow::matrix::Combination;
use lcr_workflow::{
    BoolOrExpr, Defaults, Env, Job, JobBody, NumberOrExpr, Step, StepAction, Workflow,
};
use serde_json::{Value as JsonValue, json};
use thiserror::Error;

use crate::actions::ResolvedAction;
use crate::container::WORKSPACE_DIR;
use crate::file_commands::{FileCommand, FileCommands, PrependPath};
use crate::shell::ShellCommand;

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

/// Un paso `run` listo para lanzarse en el contenedor.
#[derive(Debug, Clone, PartialEq)]
pub struct PreparedStep {
    pub index: usize,
    /// Nombre que enseña GitHub (con las expresiones del `name` ya evaluadas).
    pub name: String,
    /// `GITHUB_ACTION`: el `id` del paso o `__run`, `__run_2`…
    pub action_id: String,
    /// Script con las `${{ }}` ya sustituidas.
    pub script: String,
    /// Ruta del script dentro del contenedor.
    pub script_path: String,
    pub argv: Vec<String>,
    /// Entorno completo: variables por defecto de GitHub más workflow → job → paso.
    pub env: Env,
    /// Directorio de trabajo dentro del contenedor.
    pub working_directory: String,
}

/// Todo lo que comparten los pasos de un job: contextos fijos, entorno de workflow y job y
/// `defaults.run` ya combinados.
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
}

impl JobEnvironment {
    /// Prepara el job `job_id` del workflow. `vars` es el contexto de variables de configuración
    /// del repo (vacío si no hay).
    pub fn new(
        workflow: &Workflow,
        job_id: &str,
        matrix: Option<&MatrixPosition>,
        run: &RunInfo,
        vars: &IndexMap<String, String>,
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
        contexts.insert("github", github_context(run, job_id, None));
        contexts.insert("runner", runner_context());
        contexts.insert(
            "vars",
            ExprValue::Object(
                vars.iter()
                    .map(|(key, value)| (key.clone(), ExprValue::string(value.clone())))
                    .collect(),
            ),
        );
        // Los secretos llegan con la GitHub App (Fase 5); hasta entonces cualquier
        // `secrets.X` vale cadena vacía, igual que un secreto que no existe en GitHub.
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
        // `needs` lo rellena el planificador (Fase 4); un job sin `needs` lo ve vacío, como en
        // GitHub.
        contexts.insert("needs", ExprValue::Object(IndexMap::new()));

        let mut env = Env::new();
        render_env_layer(&workflow.env, &mut env, &contexts, |key| {
            format!("env.{key}")
        })?;
        render_env_layer(&job.env, &mut env, &contexts, |key| {
            format!("jobs.{job_id}.env.{key}")
        })?;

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
        })
    }

    /// Lo que ha dado cargar la acción del paso `index` (ver [`crate::ActionStore::resolve`]).
    pub fn set_action(&mut self, index: usize, action: Result<ResolvedAction, String>) {
        self.actions.insert(index, action);
    }

    pub fn action(&self, index: usize) -> Option<&Result<ResolvedAction, String>> {
        self.actions.get(&index)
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

    /// Prepara el paso `index` con lo que se sabe de los anteriores y el estado del job.
    pub fn prepare_step(
        &self,
        index: usize,
        steps: &StepsState,
        status: JobStatus,
    ) -> Result<PreparedStep, StepError> {
        let job_id = &self.job.id;
        let step = self.steps.get(index).ok_or_else(|| StepError::NoSuchStep {
            job: job_id.clone(),
            index,
        })?;
        let path = |field: &str| format!("jobs.{job_id}.steps[{index}].{field}");
        let StepAction::Run(script) = &step.action else {
            return Err(match self.actions.get(&index) {
                Some(Ok(action)) => StepError::Unsupported {
                    path: path("uses"),
                    reason: format!("{}, which lcr does not run yet", action.describe()),
                },
                Some(Err(message)) => StepError::Action {
                    path: path("uses"),
                    message: message.clone(),
                },
                None => StepError::Unsupported {
                    path: path("uses"),
                    reason: "actions (`uses:`) are not run yet".to_owned(),
                },
            });
        };

        let action_id = self.action_id(index, step);
        let mut contexts = self.contexts.clone();
        contexts.insert(
            "github",
            github_context(&self.run, job_id, Some(&action_id)),
        );
        contexts.insert("steps", steps.to_value());
        contexts.insert("job", job_context(status));

        // El paso ve en `env` lo de workflow, job y `GITHUB_ENV` mientras evalúa su propio `env`.
        let mut env = self.visible_env();
        render_env_layer(&step.env, &mut env, &contexts, |key| {
            path(&format!("env.{key}"))
        })?;
        contexts.insert("env", env_value(&env));
        let eval = EvalEnv {
            status,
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
        let script_path = format!("{RUNNER_TEMP_DIR}/step-{index}{}", shell.extension());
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
            name,
            env: self.process_env(&env, &action_id, index),
            action_id,
            script,
            script_path,
            argv,
            working_directory,
        })
    }

    /// Evalúa el `if:` del job (sin él, solo corre si todo va bien).
    pub fn job_condition(&self) -> Result<bool, StepError> {
        let eval = EvalEnv::new(&self.contexts);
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
        let eval = EvalEnv {
            status,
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
        let eval = EvalEnv {
            status,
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

    fn step_path(&self, index: usize, field: &str) -> String {
        format!("jobs.{}.steps[{index}].{field}", self.job.id)
    }

    /// Contextos del job con el `env` de workflow y job, para sus propios campos.
    fn job_eval_contexts(&self) -> Contexts {
        let mut contexts = self.contexts.clone();
        contexts.insert("env", env_value(&self.env));
        contexts
    }

    /// Entorno de workflow y job con lo de `GITHUB_ENV` encima.
    fn visible_env(&self) -> Env {
        let mut env = self.env.clone();
        for (key, value) in &self.file_env {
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
            github_context(&self.run, &self.job.id, Some(&self.action_id(index, step))),
        );
        contexts.insert("steps", steps.to_value());
        contexts.insert("job", job_context(status));
        contexts.insert("env", env_value(&self.visible_env()));
        Ok((step, contexts))
    }

    /// `GITHUB_ACTION` de un paso `run`: su `id`, o `__run`, `__run_2`… por orden entre los que
    /// no tienen.
    fn action_id(&self, index: usize, step: &Step) -> String {
        if let Some(id) = &step.id {
            return id.clone();
        }
        let unnamed_before = self.steps[..index]
            .iter()
            .filter(|previous| {
                previous.id.is_none() && matches!(previous.action, StepAction::Run(_))
            })
            .count();
        if unnamed_before == 0 {
            "__run".to_owned()
        } else {
            format!("__run_{}", unnamed_before + 1)
        }
    }

    /// Entorno del proceso. `CI` se puede pisar; las `GITHUB_*` y `RUNNER_*` por defecto no, como
    /// en GitHub, así que van después del entorno del usuario.
    fn process_env(&self, user_env: &Env, action_id: &str, index: usize) -> Env {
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
            env.insert(command.env_var().to_owned(), command.path(index));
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

/// Evalúa una capa de `env` sobre lo acumulado: cada valor ve en `env` las capas anteriores.
fn render_env_layer(
    layer: &Env,
    env: &mut Env,
    contexts: &Contexts,
    path: impl Fn(&str) -> String,
) -> Result<(), StepError> {
    if layer.is_empty() {
        return Ok(());
    }
    let mut layer_contexts = contexts.clone();
    layer_contexts.insert("env", env_value(env));
    let eval = EvalEnv::new(&layer_contexts);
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

fn github_context(run: &RunInfo, job_id: &str, action: Option<&str>) -> ExprValue {
    ExprValue::from(json!({
        "action": action.unwrap_or_default(),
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
        "workflow": run.workflow,
        "workspace": WORKSPACE_DIR,
    }))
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
    let (fail_fast, max_parallel) = match &job.strategy {
        Some(strategy) => {
            let eval = EvalEnv::new(contexts);
            let fail_fast = match &strategy.fail_fast {
                BoolOrExpr::Literal(flag) => *flag,
                BoolOrExpr::Expr(text) => evaluate_value(text, &eval)
                    .map_err(|source| StepError::Expr {
                        path: format!("jobs.{}.strategy.fail-fast", job.id),
                        source,
                    })?
                    .is_truthy(),
            };
            // Sin `max-parallel`, GitHub pone el total de combinaciones.
            let max_parallel = match &strategy.max_parallel {
                Some(NumberOrExpr::Literal(number)) => *number,
                Some(NumberOrExpr::Expr(text)) => evaluate_value(text, &eval)
                    .map_err(|source| StepError::Expr {
                        path: format!("jobs.{}.strategy.max-parallel", job.id),
                        source,
                    })?
                    .to_number(),
                None => total as f64,
            };
            (fail_fast, max_parallel)
        }
        None => (true, 1.0),
    };
    Ok(ExprValue::Object(IndexMap::from([
        ("fail-fast".to_owned(), ExprValue::Bool(fail_fast)),
        ("job-index".to_owned(), ExprValue::Number(index as f64)),
        ("job-total".to_owned(), ExprValue::Number(total as f64)),
        ("max-parallel".to_owned(), ExprValue::Number(max_parallel)),
    ])))
}

fn job_context(status: JobStatus) -> ExprValue {
    let status = match status {
        JobStatus::Success => "success",
        JobStatus::Failure => "failure",
        JobStatus::Cancelled => "cancelled",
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
        assert_eq!(second.script, "echo job main");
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
        assert_eq!(second.script, "echo multi\nline");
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
        assert_eq!(first.script_path, format!("{RUNNER_TEMP_DIR}/step-0.sh"));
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
        assert_eq!(step.script, "echo 3.13 1/2 failure 1.2 failure Linux .");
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
        assert_eq!(prepare(&env, 0).script, "echo debug false true");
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
"#;
        let mut env = job_env(yaml, "build");
        let manifest =
            lcr_workflow::parse_action("runs:\n  using: node20\n  main: a.js\n").expect("action");
        env.set_action(
            0,
            Ok(ResolvedAction::Manifest {
                written: "actions/checkout@v4".to_owned(),
                sha: Some("11bd71901bbe5b1630ceea73d27597364c9af683".to_owned()),
                dir: std::path::PathBuf::from("/cache/checkout"),
                manifest: Box::new(manifest),
            }),
        );
        env.set_action(1, Err("can't find `action.yml`".to_owned()));
        env.set_action(2, Ok(ResolvedAction::DockerImage("alpine:3".to_owned())));
        let error = |index| {
            env.prepare_step(index, &StepsState::default(), JobStatus::Success)
                .expect_err("actions are not run yet")
        };
        assert_eq!(
            error(0).to_string(),
            "jobs.build.steps[0].uses: `actions/checkout@v4` (11bd719) is a JavaScript action \
             (node20), which lcr does not run yet"
        );
        assert!(matches!(error(0), StepError::Unsupported { .. }));
        assert_eq!(
            error(1),
            StepError::Action {
                path: "jobs.build.steps[1].uses".to_owned(),
                message: "can't find `action.yml`".to_owned()
            }
        );
        assert!(error(2).to_string().contains("Docker container action"));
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
}
