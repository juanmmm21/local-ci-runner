//! Modelo tipado del manifiesto de una acción (`action.yml` / `action.yaml`) y su lector.
//!
//! A diferencia de los workflows, las claves de primer nivel que no se conocen se ignoran: los
//! manifiestos son de terceros y llevan cosas que al runner no le importan (`branding`, `author`
//! o campos propios de la Marketplace). Dentro de `runs` sí se es estricto, porque ahí cada clave
//! cambia cómo se ejecuta la acción.

use indexmap::IndexMap;
use serde_yaml_ng::{Mapping, Value};

use crate::error::WorkflowError;
use crate::model::{Env, Step, StepAction};
use crate::parse::{
    as_mapping, check_keys, get, invalid, join, key_string, opt_env, opt_string, parse_steps,
    scalar_string, string_or_list,
};

/// Nombres de manifiesto que acepta GitHub, en el orden en que los busca.
pub const ACTION_MANIFEST_NAMES: [&str; 2] = ["action.yml", "action.yaml"];

/// Una acción ya leída de su manifiesto.
#[derive(Debug, Clone, PartialEq)]
pub struct ActionManifest {
    pub name: Option<String>,
    pub description: Option<String>,
    pub inputs: IndexMap<String, ActionInput>,
    pub outputs: IndexMap<String, ActionOutput>,
    pub runs: ActionRuns,
}

#[derive(Debug, Clone, PartialEq, Default)]
pub struct ActionInput {
    pub description: Option<String>,
    pub required: bool,
    /// Sin evaluar: los valores por defecto pueden llevar `${{ github.token }}` y similares.
    pub default: Option<String>,
    pub deprecation_message: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Default)]
pub struct ActionOutput {
    pub description: Option<String>,
    /// Solo en las compuestas: de dónde sale la salida (`${{ steps.x.outputs.y }}`).
    pub value: Option<String>,
}

/// Cómo se ejecuta la acción (`runs.using` y lo suyo).
#[derive(Debug, Clone, PartialEq)]
pub enum ActionRuns {
    Node(NodeAction),
    Composite(CompositeAction),
    Docker(DockerAction),
}

impl ActionRuns {
    /// Lo que pone en `runs.using`, en minúsculas.
    pub fn using(&self) -> &str {
        match self {
            ActionRuns::Node(node) => &node.using,
            ActionRuns::Composite(_) => "composite",
            ActionRuns::Docker(_) => "docker",
        }
    }

    /// El tipo de acción en palabras, para mensajes.
    pub fn kind_name(&self) -> String {
        match self {
            ActionRuns::Node(node) => format!("JavaScript action ({})", node.using),
            ActionRuns::Composite(_) => "composite action".to_owned(),
            ActionRuns::Docker(docker) => match &docker.image {
                DockerImage::Dockerfile(_) => {
                    "Docker action (built from its Dockerfile)".to_owned()
                }
                DockerImage::Registry(image) => format!("Docker action (`{image}`)"),
            },
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct NodeAction {
    /// `node12`, `node16`, `node20` o `node24`.
    pub using: String,
    pub main: String,
    pub pre: Option<String>,
    pub pre_if: Option<String>,
    pub post: Option<String>,
    pub post_if: Option<String>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct CompositeAction {
    pub steps: Vec<Step>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct DockerAction {
    pub image: DockerImage,
    pub env: Env,
    pub entrypoint: Option<String>,
    pub args: Vec<String>,
    pub pre_entrypoint: Option<String>,
    pub pre_if: Option<String>,
    pub post_entrypoint: Option<String>,
    pub post_if: Option<String>,
}

#[derive(Debug, Clone, PartialEq)]
pub enum DockerImage {
    /// Ruta a un Dockerfile dentro de la acción.
    Dockerfile(String),
    /// `docker://imagen:etiqueta`, sin el prefijo.
    Registry(String),
}

const NODE_VERSIONS: [&str; 4] = ["node12", "node16", "node20", "node24"];
const NODE_KEYS: &[&str] = &["using", "main", "pre", "pre-if", "post", "post-if"];
const COMPOSITE_KEYS: &[&str] = &["using", "steps"];
const DOCKER_KEYS: &[&str] = &[
    "using",
    "image",
    "env",
    "entrypoint",
    "args",
    "pre-entrypoint",
    "pre-if",
    "post-entrypoint",
    "post-if",
];
const INPUT_KEYS: &[&str] = &["description", "required", "default", "deprecationMessage"];
const OUTPUT_KEYS: &[&str] = &["description", "value"];

/// Lee el manifiesto de una acción desde su texto YAML. Los errores llevan la ruta del campo
/// dentro del manifiesto (`runs.main`, `inputs.token.required`).
pub fn parse_action(source: &str) -> Result<ActionManifest, WorkflowError> {
    let mut root: Value = serde_yaml_ng::from_str(source)?;
    root.apply_merge()?;
    let map = as_mapping(&root, "")?;
    let runs = get(map, "runs").ok_or_else(|| invalid("runs", "the action has no `runs`"))?;
    Ok(ActionManifest {
        name: opt_string(map, "name", "")?,
        description: opt_string(map, "description", "")?,
        inputs: parse_inputs(map)?,
        outputs: parse_outputs(map)?,
        runs: parse_runs(runs)?,
    })
}

fn parse_inputs(map: &Mapping) -> Result<IndexMap<String, ActionInput>, WorkflowError> {
    let mut inputs = IndexMap::new();
    let Some(value) = entries(map, "inputs")? else {
        return Ok(inputs);
    };
    for (key, input) in value {
        let id = key_string(key, "inputs")?;
        let path = format!("inputs.{id}");
        let input = match input {
            // `inputs: { token: }` es válido: una entrada sin descripción ni valor por defecto.
            Value::Null => ActionInput::default(),
            _ => {
                let input_map = as_mapping(input, &path)?;
                check_keys(input_map, INPUT_KEYS, &path)?;
                ActionInput {
                    description: opt_string(input_map, "description", &path)?,
                    required: opt_loose_bool(input_map, "required", &path)?,
                    default: opt_string(input_map, "default", &path)?,
                    deprecation_message: opt_string(input_map, "deprecationMessage", &path)?,
                }
            }
        };
        // GitHub pasa los nombres de entrada a `INPUT_<NOMBRE>` en mayúsculas: dos que solo se
        // distinguen por mayúsculas chocarían.
        if inputs
            .keys()
            .any(|seen: &String| seen.eq_ignore_ascii_case(&id))
        {
            return Err(invalid(
                &path,
                "duplicate input (input names are case-insensitive)",
            ));
        }
        inputs.insert(id, input);
    }
    Ok(inputs)
}

fn parse_outputs(map: &Mapping) -> Result<IndexMap<String, ActionOutput>, WorkflowError> {
    let mut outputs = IndexMap::new();
    let Some(value) = entries(map, "outputs")? else {
        return Ok(outputs);
    };
    for (key, output) in value {
        let id = key_string(key, "outputs")?;
        let path = format!("outputs.{id}");
        let output = match output {
            Value::Null => ActionOutput::default(),
            _ => {
                let output_map = as_mapping(output, &path)?;
                check_keys(output_map, OUTPUT_KEYS, &path)?;
                ActionOutput {
                    description: opt_string(output_map, "description", &path)?,
                    value: opt_string(output_map, "value", &path)?,
                }
            }
        };
        outputs.insert(id, output);
    }
    Ok(outputs)
}

fn parse_runs(value: &Value) -> Result<ActionRuns, WorkflowError> {
    let map = as_mapping(value, "runs")?;
    let using = opt_string(map, "using", "runs")?
        .ok_or_else(|| invalid("runs.using", "the action does not say how it runs"))?
        .to_ascii_lowercase();
    match using.as_str() {
        "composite" => {
            check_keys(map, COMPOSITE_KEYS, "runs")?;
            let steps = get(map, "steps")
                .ok_or_else(|| invalid("runs.steps", "a composite action needs `steps`"))?;
            let steps = parse_steps(steps, "runs.steps")?;
            for (index, step) in steps.iter().enumerate() {
                check_composite_step(step, &format!("runs.steps[{index}]"))?;
            }
            Ok(ActionRuns::Composite(CompositeAction { steps }))
        }
        "docker" => {
            check_keys(map, DOCKER_KEYS, "runs")?;
            let image = opt_string(map, "image", "runs")?
                .filter(|image| !image.trim().is_empty())
                .ok_or_else(|| invalid("runs.image", "a Docker action needs an `image`"))?;
            let image = match image.trim().strip_prefix("docker://") {
                Some("") => return Err(invalid("runs.image", "`docker://` needs an image")),
                Some(registry) => DockerImage::Registry(registry.to_owned()),
                None => DockerImage::Dockerfile(image.trim().to_owned()),
            };
            let args = match get(map, "args") {
                None => Vec::new(),
                Some(args) => string_or_list(args, "runs.args")?,
            };
            Ok(ActionRuns::Docker(DockerAction {
                image,
                env: opt_env(map, "env", "runs")?,
                entrypoint: opt_string(map, "entrypoint", "runs")?,
                args,
                pre_entrypoint: opt_string(map, "pre-entrypoint", "runs")?,
                pre_if: opt_string(map, "pre-if", "runs")?,
                post_entrypoint: opt_string(map, "post-entrypoint", "runs")?,
                post_if: opt_string(map, "post-if", "runs")?,
            }))
        }
        node if NODE_VERSIONS.contains(&node) => {
            check_keys(map, NODE_KEYS, "runs")?;
            let main = opt_string(map, "main", "runs")?
                .filter(|main| !main.trim().is_empty())
                .ok_or_else(|| invalid("runs.main", "a JavaScript action needs `main`"))?;
            Ok(ActionRuns::Node(NodeAction {
                using,
                main,
                pre: opt_string(map, "pre", "runs")?,
                pre_if: opt_string(map, "pre-if", "runs")?,
                post: opt_string(map, "post", "runs")?,
                post_if: opt_string(map, "post-if", "runs")?,
            }))
        }
        other => Err(invalid(
            "runs.using",
            &format!(
                "`{other}` is not a known way to run an action (expected {}, `composite` or `docker`)",
                NODE_VERSIONS
                    .map(|version| format!("`{version}`"))
                    .join(", ")
            ),
        )),
    }
}

/// Lo que GitHub no admite en los pasos de una acción compuesta aunque sí en los de un workflow.
fn check_composite_step(step: &Step, path: &str) -> Result<(), WorkflowError> {
    if step.timeout_minutes.is_some() {
        return Err(invalid(
            &join(path, "timeout-minutes"),
            "steps of a composite action cannot set `timeout-minutes`",
        ));
    }
    if matches!(step.action, StepAction::Run(_)) && step.shell.is_none() {
        return Err(invalid(
            &join(path, "shell"),
            "`run` steps of a composite action must set `shell`",
        ));
    }
    Ok(())
}

/// Un mapa opcional de primer nivel (`inputs`, `outputs`).
fn entries<'a>(map: &'a Mapping, key: &str) -> Result<Option<&'a Mapping>, WorkflowError> {
    match get(map, key) {
        None | Some(Value::Null) => Ok(None),
        Some(value) => as_mapping(value, key).map(Some),
    }
}

/// `required` aparece escrito como booleano o como cadena (`'true'`) en acciones muy usadas; el
/// runner oficial acepta las dos formas.
fn opt_loose_bool(map: &Mapping, key: &str, path: &str) -> Result<bool, WorkflowError> {
    let field_path = join(path, key);
    match get(map, key) {
        None | Some(Value::Null) => Ok(false),
        Some(Value::Bool(flag)) => Ok(*flag),
        Some(value @ Value::String(_)) => {
            let text = scalar_string(value, &field_path)?;
            match text.trim().to_ascii_lowercase().as_str() {
                "true" => Ok(true),
                "false" | "" => Ok(false),
                _ => Err(invalid(&field_path, "expected `true` or `false`")),
            }
        }
        Some(_) => Err(invalid(&field_path, "expected `true` or `false`")),
    }
}
