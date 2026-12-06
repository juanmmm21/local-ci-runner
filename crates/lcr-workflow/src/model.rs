//! Modelo tipado de un workflow de GitHub Actions.
//!
//! Las cadenas que pueden llevar expresiones `${{ }}` se guardan tal cual: se evalúan en tiempo de
//! ejecución, cuando existen los contextos (`github`, `matrix`, `needs`…).

use indexmap::IndexMap;
use serde_json::Value as JsonValue;

/// Variables de entorno en el orden en que se escribieron.
pub type Env = IndexMap<String, String>;

/// Un workflow completo (`.github/workflows/*.yml`).
#[derive(Debug, Clone, PartialEq)]
pub struct Workflow {
    pub name: Option<String>,
    pub run_name: Option<String>,
    pub on: Triggers,
    pub env: Env,
    pub defaults: Defaults,
    pub concurrency: Option<Concurrency>,
    pub permissions: Option<Permissions>,
    pub jobs: IndexMap<String, Job>,
}

/// Eventos que disparan el workflow, cada uno con sus filtros.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct Triggers {
    pub events: IndexMap<String, EventFilter>,
}

impl Triggers {
    pub fn get(&self, event: &str) -> Option<&EventFilter> {
        self.events.get(event)
    }
}

/// Filtros de un evento. Un campo `None` significa «sin filtro»; `Some(vec![])` es distinto y
/// GitHub lo trata como «no coincide nada», así que se conserva la diferencia.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct EventFilter {
    pub types: Option<Vec<String>>,
    pub branches: Option<Vec<String>>,
    pub branches_ignore: Option<Vec<String>>,
    pub tags: Option<Vec<String>>,
    pub tags_ignore: Option<Vec<String>>,
    pub paths: Option<Vec<String>>,
    pub paths_ignore: Option<Vec<String>>,
    /// Solo en `schedule`: una expresión cron por entrada.
    pub cron: Vec<String>,
    /// Solo en `workflow_dispatch` y `workflow_call`.
    pub inputs: IndexMap<String, WorkflowInput>,
}

#[derive(Debug, Clone, PartialEq, Default)]
pub struct WorkflowInput {
    pub description: Option<String>,
    pub required: bool,
    pub default: Option<String>,
    pub input_type: Option<String>,
    pub options: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Default)]
pub struct Defaults {
    pub shell: Option<String>,
    pub working_directory: Option<String>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Concurrency {
    pub group: String,
    pub cancel_in_progress: BoolOrExpr,
    pub queue: ConcurrencyQueue,
}

/// `concurrency.queue`: cuántos pueden esperar a la vez en el grupo.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ConcurrencyQueue {
    /// Uno como mucho: el que llega sustituye (cancela) al que esperaba. Lo de siempre.
    #[default]
    Single,
    /// Hasta [`ConcurrencyQueue::MAX_PENDING`] en fila, por orden de llegada; los que no caben
    /// se cancelan.
    Max,
}

impl ConcurrencyQueue {
    /// Tope de `queue: max` en GitHub.
    pub const MAX_PENDING: usize = 100;

    pub fn as_str(self) -> &'static str {
        match self {
            ConcurrencyQueue::Single => "single",
            ConcurrencyQueue::Max => "max",
        }
    }

    /// Cuántos pueden esperar en el grupo con esta política.
    pub fn capacity(self) -> usize {
        match self {
            ConcurrencyQueue::Single => 1,
            ConcurrencyQueue::Max => Self::MAX_PENDING,
        }
    }
}

/// Los permisos solo importan al pedir el token de la App; se guardan sin interpretar.
#[derive(Debug, Clone, PartialEq)]
pub enum Permissions {
    ReadAll,
    WriteAll,
    /// `{}`: ningún permiso.
    Scoped(IndexMap<String, String>),
}

/// Un booleano que puede venir escrito como expresión (`${{ matrix.experimental }}`).
#[derive(Debug, Clone, PartialEq)]
pub enum BoolOrExpr {
    Literal(bool),
    Expr(String),
}

/// Un número que puede venir escrito como expresión.
#[derive(Debug, Clone, PartialEq)]
pub enum NumberOrExpr {
    Literal(f64),
    Expr(String),
}

#[derive(Debug, Clone, PartialEq)]
pub struct Job {
    pub id: String,
    pub name: Option<String>,
    pub needs: Vec<String>,
    pub if_condition: Option<String>,
    pub runs_on: RunsOn,
    pub env: Env,
    pub defaults: Defaults,
    pub strategy: Option<Strategy>,
    pub container: Option<Container>,
    pub services: IndexMap<String, Container>,
    pub timeout_minutes: Option<NumberOrExpr>,
    pub continue_on_error: BoolOrExpr,
    pub outputs: IndexMap<String, String>,
    pub concurrency: Option<Concurrency>,
    pub permissions: Option<Permissions>,
    pub environment: Option<String>,
    pub body: JobBody,
}

/// Dónde pide correr el job.
#[derive(Debug, Clone, PartialEq)]
pub enum RunsOn {
    /// Etiquetas literales, p. ej. `["ubuntu-latest"]` o `["self-hosted", "linux"]`.
    Labels(Vec<String>),
    /// Una expresión que se resuelve al expandir la matriz (`${{ matrix.os }}`).
    Expr(String),
    /// La forma `{ group, labels }` de los grupos de runners de GitHub.
    Group {
        group: Option<String>,
        labels: Vec<String>,
    },
}

#[derive(Debug, Clone, PartialEq)]
pub enum JobBody {
    Steps(Vec<Step>),
    /// Un job que llama a un workflow reutilizable (`uses: owner/repo/.github/workflows/x.yml@ref`).
    Reusable {
        uses: String,
        with: IndexMap<String, String>,
        secrets: ReusableSecrets,
    },
}

#[derive(Debug, Clone, PartialEq)]
pub enum ReusableSecrets {
    None,
    Inherit,
    Explicit(IndexMap<String, String>),
}

#[derive(Debug, Clone, PartialEq)]
pub struct Strategy {
    pub matrix: Matrix,
    pub fail_fast: BoolOrExpr,
    pub max_parallel: Option<NumberOrExpr>,
}

#[derive(Debug, Clone, PartialEq)]
pub enum Matrix {
    /// `matrix: ${{ fromJSON(needs.setup.outputs.matrix) }}`
    Expr(String),
    Literal(MatrixLiteral),
}

#[derive(Debug, Clone, PartialEq, Default)]
pub struct MatrixLiteral {
    pub dimensions: IndexMap<String, MatrixDimension>,
    pub include: Vec<IndexMap<String, JsonValue>>,
    pub exclude: Vec<IndexMap<String, JsonValue>>,
}

#[derive(Debug, Clone, PartialEq)]
pub enum MatrixDimension {
    Values(Vec<JsonValue>),
    Expr(String),
}

#[derive(Debug, Clone, PartialEq)]
pub struct Container {
    pub image: String,
    pub env: Env,
    pub ports: Vec<String>,
    pub volumes: Vec<String>,
    pub options: Option<String>,
    pub credentials: Option<Credentials>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Credentials {
    pub username: String,
    pub password: String,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Step {
    pub id: Option<String>,
    pub name: Option<String>,
    pub if_condition: Option<String>,
    pub env: Env,
    pub continue_on_error: BoolOrExpr,
    pub timeout_minutes: Option<NumberOrExpr>,
    pub working_directory: Option<String>,
    pub shell: Option<String>,
    pub action: StepAction,
}

impl Step {
    /// Nombre que GitHub enseña para el paso cuando no tiene `name`.
    pub fn display_name(&self) -> String {
        if let Some(name) = &self.name {
            return name.clone();
        }
        match &self.action {
            StepAction::Run(script) => {
                let first_line = script.lines().next().unwrap_or_default().trim();
                format!("Run {first_line}")
            }
            StepAction::Uses { reference, .. } => format!("Run {}", reference.as_written()),
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub enum StepAction {
    Run(String),
    Uses {
        reference: ActionRef,
        with: IndexMap<String, String>,
    },
}

/// A qué apunta un `uses:` de un paso.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ActionRef {
    /// `owner/repo@ref` u `owner/repo/subcarpeta@ref`.
    Remote {
        owner: String,
        repo: String,
        path: Option<String>,
        git_ref: String,
    },
    /// `./ruta/dentro/del/repo`.
    Local(String),
    /// `docker://imagen:etiqueta`.
    Docker(String),
}

impl ActionRef {
    /// Lo que había escrito en el YAML, para mensajes y nombres de pasos.
    pub fn as_written(&self) -> String {
        match self {
            ActionRef::Remote {
                owner,
                repo,
                path,
                git_ref,
            } => match path {
                Some(path) => format!("{owner}/{repo}/{path}@{git_ref}"),
                None => format!("{owner}/{repo}@{git_ref}"),
            },
            ActionRef::Local(path) => path.clone(),
            ActionRef::Docker(image) => format!("docker://{image}"),
        }
    }
}
