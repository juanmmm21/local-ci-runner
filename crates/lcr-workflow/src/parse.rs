//! Del YAML al modelo tipado.
//!
//! Se recorre el `Value` de YAML a mano en vez de derivar `Deserialize`: muchos campos de Actions
//! admiten varias formas (`on: push`, `on: [push]`, `on: {push: …}`) y así cada error lleva la ruta
//! exacta del campo (`jobs.build.steps[2].uses`), que es lo que hace falta para arreglarlo.

use indexmap::IndexMap;
use serde_json::Value as JsonValue;
use serde_yaml_ng::{Mapping, Value};

use crate::error::WorkflowError;
use crate::model::{
    ActionRef, BoolOrExpr, Concurrency, ConcurrencyQueue, Container, Credentials, Defaults, Env,
    EventFilter, Job, JobBody, Matrix, MatrixDimension, MatrixLiteral, NumberOrExpr, Permissions,
    ReusableSecrets, RunsOn, Step, StepAction, Strategy, Triggers, Workflow, WorkflowInput,
};

const WORKFLOW_KEYS: &[&str] = &[
    "name",
    "run-name",
    "on",
    "env",
    "defaults",
    "concurrency",
    "permissions",
    "jobs",
];

const JOB_KEYS: &[&str] = &[
    "name",
    "needs",
    "runs-on",
    "if",
    "env",
    "defaults",
    "strategy",
    "container",
    "services",
    "timeout-minutes",
    "continue-on-error",
    "outputs",
    "concurrency",
    "permissions",
    "environment",
    "steps",
    "uses",
    "with",
    "secrets",
    "snapshot",
];

const STEP_KEYS: &[&str] = &[
    "id",
    "name",
    "if",
    "env",
    "continue-on-error",
    "timeout-minutes",
    "working-directory",
    "shell",
    "run",
    "uses",
    "with",
];

/// Lee un workflow desde su texto YAML.
pub fn parse_workflow(source: &str) -> Result<Workflow, WorkflowError> {
    let mut root: Value = serde_yaml_ng::from_str(source)?;
    // Anclas y `<<:` son válidos en Actions desde 2025; se resuelven antes de mirar la estructura.
    root.apply_merge()?;
    let map = as_mapping(&root, "")?;
    check_keys(map, WORKFLOW_KEYS, "")?;

    let on_value = get(map, "on").ok_or_else(|| invalid("on", "the workflow has no triggers"))?;
    let jobs_value = get(map, "jobs").ok_or_else(|| invalid("jobs", "the workflow has no jobs"))?;

    Ok(Workflow {
        name: opt_string(map, "name", "")?,
        run_name: opt_string(map, "run-name", "")?,
        on: parse_triggers(on_value)?,
        env: opt_env(map, "env", "")?,
        defaults: opt_defaults(map, "")?,
        concurrency: opt_concurrency(map, "")?,
        permissions: opt_permissions(map, "")?,
        jobs: parse_jobs(jobs_value)?,
    })
}

// --- Disparadores -----------------------------------------------------------------------------

fn parse_triggers(value: &Value) -> Result<Triggers, WorkflowError> {
    let mut events = IndexMap::new();
    match value {
        Value::String(event) => {
            events.insert(event.clone(), EventFilter::default());
        }
        Value::Sequence(items) => {
            for (index, item) in items.iter().enumerate() {
                let event = scalar_string(item, &format!("on[{index}]"))?;
                events.insert(event, EventFilter::default());
            }
        }
        Value::Mapping(map) => {
            for (key, config) in map {
                let event = key_string(key, "on")?;
                let path = format!("on.{event}");
                let filter = parse_event_filter(&event, config, &path)?;
                events.insert(event, filter);
            }
        }
        _ => {
            return Err(invalid(
                "on",
                "expected an event name, a list of events or a map of events",
            ));
        }
    }
    if events.is_empty() {
        return Err(invalid("on", "the workflow has no triggers"));
    }
    Ok(Triggers { events })
}

fn parse_event_filter(
    event: &str,
    value: &Value,
    path: &str,
) -> Result<EventFilter, WorkflowError> {
    let mut filter = EventFilter::default();
    if event == "schedule" {
        let items = as_sequence(value, path)?;
        for (index, item) in items.iter().enumerate() {
            let item_path = format!("{path}[{index}]");
            let entry = as_mapping(item, &item_path)?;
            check_keys(entry, &["cron"], &item_path)?;
            let cron = opt_string(entry, "cron", &item_path)?
                .ok_or_else(|| invalid(&format!("{item_path}.cron"), "missing cron expression"))?;
            // GitHub rechaza el workflow entero si un cron no se entiende.
            crate::cron::CronSchedule::parse(&cron)
                .map_err(|problem| invalid(&format!("{item_path}.cron"), &problem.to_string()))?;
            filter.cron.push(cron);
        }
        return Ok(filter);
    }

    let map = match value {
        Value::Null => return Ok(filter),
        Value::Mapping(map) => map,
        _ => return Err(invalid(path, "expected a map of filters or nothing")),
    };
    filter.types = opt_string_list(map, "types", path)?;
    filter.branches = opt_string_list(map, "branches", path)?;
    filter.branches_ignore = opt_string_list(map, "branches-ignore", path)?;
    filter.tags = opt_string_list(map, "tags", path)?;
    filter.tags_ignore = opt_string_list(map, "tags-ignore", path)?;
    filter.paths = opt_string_list(map, "paths", path)?;
    filter.paths_ignore = opt_string_list(map, "paths-ignore", path)?;

    if filter.branches.is_some() && filter.branches_ignore.is_some() {
        return Err(invalid(
            path,
            "`branches` and `branches-ignore` cannot be used together",
        ));
    }
    if filter.tags.is_some() && filter.tags_ignore.is_some() {
        return Err(invalid(
            path,
            "`tags` and `tags-ignore` cannot be used together",
        ));
    }
    if filter.paths.is_some() && filter.paths_ignore.is_some() {
        return Err(invalid(
            path,
            "`paths` and `paths-ignore` cannot be used together",
        ));
    }

    for (key, patterns) in [
        ("branches", &filter.branches),
        ("branches-ignore", &filter.branches_ignore),
        ("tags", &filter.tags),
        ("tags-ignore", &filter.tags_ignore),
        ("paths", &filter.paths),
        ("paths-ignore", &filter.paths_ignore),
    ] {
        if let Some(patterns) = patterns {
            crate::trigger::compile(patterns, path, key)?;
        }
    }

    if let Some(inputs) = get(map, "inputs") {
        let inputs_path = format!("{path}.inputs");
        let inputs_map = as_mapping(inputs, &inputs_path)?;
        for (key, input) in inputs_map {
            let name = key_string(key, &inputs_path)?;
            let input_path = format!("{inputs_path}.{name}");
            filter
                .inputs
                .insert(name, parse_workflow_input(input, &input_path)?);
        }
    }
    Ok(filter)
}

fn parse_workflow_input(value: &Value, path: &str) -> Result<WorkflowInput, WorkflowError> {
    let map = match value {
        Value::Null => return Ok(WorkflowInput::default()),
        Value::Mapping(map) => map,
        _ => return Err(invalid(path, "expected a map describing the input")),
    };
    Ok(WorkflowInput {
        description: opt_string(map, "description", path)?,
        required: match get(map, "required") {
            None => false,
            Some(value) => as_bool(value, &format!("{path}.required"))?,
        },
        default: opt_string(map, "default", path)?,
        input_type: opt_string(map, "type", path)?,
        options: opt_string_list(map, "options", path)?.unwrap_or_default(),
    })
}

// --- Jobs -------------------------------------------------------------------------------------

fn parse_jobs(value: &Value) -> Result<IndexMap<String, Job>, WorkflowError> {
    let map = as_mapping(value, "jobs")?;
    if map.is_empty() {
        return Err(invalid("jobs", "the workflow has no jobs"));
    }
    let mut jobs = IndexMap::new();
    for (key, job_value) in map {
        let id = key_string(key, "jobs")?;
        let path = format!("jobs.{id}");
        if !is_valid_identifier(&id) {
            return Err(invalid(
                &path,
                "job ids must start with a letter or `_` and contain only letters, digits, `-` and `_`",
            ));
        }
        let job = parse_job(&id, job_value, &path)?;
        jobs.insert(id, job);
    }
    Ok(jobs)
}

fn parse_job(id: &str, value: &Value, path: &str) -> Result<Job, WorkflowError> {
    let map = as_mapping(value, path)?;
    check_keys(map, JOB_KEYS, path)?;

    let body = match (get(map, "steps"), get(map, "uses")) {
        (Some(_), Some(_)) => {
            return Err(invalid(
                path,
                "a job has either `steps` or `uses`, not both",
            ));
        }
        (None, None) => return Err(invalid(path, "a job needs `steps` or `uses`")),
        (Some(steps), None) => JobBody::Steps(parse_steps(steps, &format!("{path}.steps"))?),
        (None, Some(uses)) => JobBody::Reusable {
            uses: scalar_string(uses, &format!("{path}.uses"))?,
            with: opt_string_map(map, "with", path)?,
            secrets: parse_reusable_secrets(get(map, "secrets"), &format!("{path}.secrets"))?,
        },
    };

    let runs_on = match (get(map, "runs-on"), &body) {
        (Some(value), _) => parse_runs_on(value, &format!("{path}.runs-on"))?,
        (None, JobBody::Reusable { .. }) => RunsOn::Labels(Vec::new()),
        (None, JobBody::Steps(_)) => {
            return Err(invalid(path, "a job with `steps` needs `runs-on`"));
        }
    };

    Ok(Job {
        id: id.to_owned(),
        name: opt_string(map, "name", path)?,
        needs: match get(map, "needs") {
            None => Vec::new(),
            Some(value) => string_or_list(value, &format!("{path}.needs"))?,
        },
        if_condition: opt_string(map, "if", path)?,
        runs_on,
        env: opt_env(map, "env", path)?,
        defaults: opt_defaults(map, path)?,
        strategy: match get(map, "strategy") {
            None => None,
            Some(value) => Some(parse_strategy(value, &format!("{path}.strategy"))?),
        },
        container: match get(map, "container") {
            None => None,
            Some(value) => Some(parse_container(value, &format!("{path}.container"))?),
        },
        services: parse_services(get(map, "services"), &format!("{path}.services"))?,
        timeout_minutes: opt_number_or_expr(map, "timeout-minutes", path)?,
        continue_on_error: opt_bool_or_expr(map, "continue-on-error", path)?
            .unwrap_or(BoolOrExpr::Literal(false)),
        outputs: opt_string_map(map, "outputs", path)?,
        concurrency: opt_concurrency(map, path)?,
        permissions: opt_permissions(map, path)?,
        environment: match get(map, "environment") {
            None => None,
            Some(Value::Mapping(env_map)) => {
                opt_string(env_map, "name", &format!("{path}.environment"))?
            }
            Some(value) => Some(scalar_string(value, &format!("{path}.environment"))?),
        },
        body,
    })
}

fn parse_runs_on(value: &Value, path: &str) -> Result<RunsOn, WorkflowError> {
    match value {
        Value::String(label) if label.contains("${{") => Ok(RunsOn::Expr(label.clone())),
        Value::String(label) => Ok(RunsOn::Labels(vec![label.clone()])),
        Value::Sequence(_) => Ok(RunsOn::Labels(string_or_list(value, path)?)),
        Value::Mapping(map) => {
            check_keys(map, &["group", "labels"], path)?;
            Ok(RunsOn::Group {
                group: opt_string(map, "group", path)?,
                labels: match get(map, "labels") {
                    None => Vec::new(),
                    Some(labels) => string_or_list(labels, &format!("{path}.labels"))?,
                },
            })
        }
        _ => Err(invalid(
            path,
            "expected a label, a list of labels or a group",
        )),
    }
}

fn parse_reusable_secrets(
    value: Option<&Value>,
    path: &str,
) -> Result<ReusableSecrets, WorkflowError> {
    match value {
        None => Ok(ReusableSecrets::None),
        Some(Value::String(text)) if text == "inherit" => Ok(ReusableSecrets::Inherit),
        Some(Value::Mapping(map)) => Ok(ReusableSecrets::Explicit(string_map(map, path)?)),
        Some(_) => Err(invalid(path, "expected `inherit` or a map of secrets")),
    }
}

fn parse_strategy(value: &Value, path: &str) -> Result<Strategy, WorkflowError> {
    let map = as_mapping(value, path)?;
    check_keys(map, &["matrix", "fail-fast", "max-parallel"], path)?;
    let matrix_value =
        get(map, "matrix").ok_or_else(|| invalid(path, "a strategy needs a `matrix`"))?;
    Ok(Strategy {
        matrix: parse_matrix(matrix_value, &format!("{path}.matrix"))?,
        fail_fast: opt_bool_or_expr(map, "fail-fast", path)?.unwrap_or(BoolOrExpr::Literal(true)),
        max_parallel: opt_number_or_expr(map, "max-parallel", path)?,
    })
}

fn parse_matrix(value: &Value, path: &str) -> Result<Matrix, WorkflowError> {
    let map = match value {
        Value::String(expr) if expr.contains("${{") => return Ok(Matrix::Expr(expr.clone())),
        Value::Mapping(map) => map,
        _ => {
            return Err(invalid(
                path,
                "expected a map of dimensions or an expression",
            ));
        }
    };
    let mut literal = MatrixLiteral::default();
    for (key, dim_value) in map {
        let name = key_string(key, path)?;
        let dim_path = format!("{path}.{name}");
        match name.as_str() {
            "include" => literal.include = parse_matrix_combinations(dim_value, &dim_path)?,
            "exclude" => literal.exclude = parse_matrix_combinations(dim_value, &dim_path)?,
            _ => {
                let dimension = match dim_value {
                    Value::String(expr) if expr.contains("${{") => {
                        MatrixDimension::Expr(expr.clone())
                    }
                    Value::Sequence(items) => MatrixDimension::Values(
                        items
                            .iter()
                            .enumerate()
                            .map(|(index, item)| to_json(item, &format!("{dim_path}[{index}]")))
                            .collect::<Result<_, _>>()?,
                    ),
                    _ => {
                        return Err(invalid(
                            &dim_path,
                            "a matrix dimension must be a list of values",
                        ));
                    }
                };
                literal.dimensions.insert(name, dimension);
            }
        }
    }
    Ok(Matrix::Literal(literal))
}

fn parse_matrix_combinations(
    value: &Value,
    path: &str,
) -> Result<Vec<IndexMap<String, JsonValue>>, WorkflowError> {
    let items = as_sequence(value, path)?;
    let mut combinations = Vec::with_capacity(items.len());
    for (index, item) in items.iter().enumerate() {
        let item_path = format!("{path}[{index}]");
        let map = as_mapping(item, &item_path)?;
        let mut combination = IndexMap::new();
        for (key, entry) in map {
            let name = key_string(key, &item_path)?;
            let entry_path = format!("{item_path}.{name}");
            combination.insert(name, to_json(entry, &entry_path)?);
        }
        combinations.push(combination);
    }
    Ok(combinations)
}

fn parse_services(
    value: Option<&Value>,
    path: &str,
) -> Result<IndexMap<String, Container>, WorkflowError> {
    let mut services = IndexMap::new();
    let Some(value) = value else {
        return Ok(services);
    };
    for (key, service) in as_mapping(value, path)? {
        let name = key_string(key, path)?;
        let service_path = format!("{path}.{name}");
        services.insert(name, parse_container(service, &service_path)?);
    }
    Ok(services)
}

fn parse_container(value: &Value, path: &str) -> Result<Container, WorkflowError> {
    let map = match value {
        Value::String(image) => {
            return Ok(Container {
                image: image.clone(),
                env: Env::new(),
                ports: Vec::new(),
                volumes: Vec::new(),
                options: None,
                credentials: None,
            });
        }
        Value::Mapping(map) => map,
        _ => return Err(invalid(path, "expected an image name or a container map")),
    };
    check_keys(
        map,
        &["image", "env", "ports", "volumes", "options", "credentials"],
        path,
    )?;
    let credentials = match get(map, "credentials") {
        None => None,
        Some(value) => {
            let cred_path = format!("{path}.credentials");
            let cred_map = as_mapping(value, &cred_path)?;
            Some(Credentials {
                username: opt_string(cred_map, "username", &cred_path)?.unwrap_or_default(),
                password: opt_string(cred_map, "password", &cred_path)?.unwrap_or_default(),
            })
        }
    };
    Ok(Container {
        image: opt_string(map, "image", path)?
            .ok_or_else(|| invalid(path, "a container needs an `image`"))?,
        env: opt_env(map, "env", path)?,
        ports: opt_string_list(map, "ports", path)?.unwrap_or_default(),
        volumes: opt_string_list(map, "volumes", path)?.unwrap_or_default(),
        options: opt_string(map, "options", path)?,
        credentials,
    })
}

// --- Pasos ------------------------------------------------------------------------------------

pub(crate) fn parse_steps(value: &Value, path: &str) -> Result<Vec<Step>, WorkflowError> {
    let items = as_sequence(value, path)?;
    if items.is_empty() {
        return Err(invalid(path, "a job needs at least one step"));
    }
    let mut steps = Vec::with_capacity(items.len());
    let mut seen_ids: Vec<String> = Vec::new();
    for (index, item) in items.iter().enumerate() {
        let step_path = format!("{path}[{index}]");
        let step = parse_step(item, &step_path)?;
        if let Some(id) = &step.id {
            if seen_ids.contains(id) {
                return Err(invalid(
                    &format!("{step_path}.id"),
                    &format!("duplicate step id `{id}`"),
                ));
            }
            seen_ids.push(id.clone());
        }
        steps.push(step);
    }
    Ok(steps)
}

fn parse_step(value: &Value, path: &str) -> Result<Step, WorkflowError> {
    let map = as_mapping(value, path)?;
    check_keys(map, STEP_KEYS, path)?;

    let action = match (get(map, "run"), get(map, "uses")) {
        (Some(_), Some(_)) => {
            return Err(invalid(path, "a step has either `run` or `uses`, not both"));
        }
        (None, None) => return Err(invalid(path, "a step needs `run` or `uses`")),
        (Some(run), None) => StepAction::Run(scalar_string(run, &format!("{path}.run"))?),
        (None, Some(uses)) => {
            let uses_path = format!("{path}.uses");
            StepAction::Uses {
                reference: parse_action_ref(&scalar_string(uses, &uses_path)?, &uses_path)?,
                with: opt_string_map(map, "with", path)?,
            }
        }
    };
    if matches!(action, StepAction::Run(_)) && get(map, "with").is_some() {
        return Err(invalid(path, "`with` only applies to steps with `uses`"));
    }

    let id = opt_string(map, "id", path)?;
    if let Some(id) = &id
        && !is_valid_identifier(id)
    {
        return Err(invalid(
            &format!("{path}.id"),
            "step ids must start with a letter or `_` and contain only letters, digits, `-` and `_`",
        ));
    }

    Ok(Step {
        id,
        name: opt_string(map, "name", path)?,
        if_condition: opt_string(map, "if", path)?,
        env: opt_env(map, "env", path)?,
        continue_on_error: opt_bool_or_expr(map, "continue-on-error", path)?
            .unwrap_or(BoolOrExpr::Literal(false)),
        timeout_minutes: opt_number_or_expr(map, "timeout-minutes", path)?,
        working_directory: opt_string(map, "working-directory", path)?,
        shell: opt_string(map, "shell", path)?,
        action,
    })
}

/// Interpreta lo escrito en un `uses:` de paso.
pub fn parse_action_ref(text: &str, path: &str) -> Result<ActionRef, WorkflowError> {
    let text = text.trim();
    if let Some(image) = text.strip_prefix("docker://") {
        if image.is_empty() {
            return Err(invalid(path, "`docker://` needs an image"));
        }
        return Ok(ActionRef::Docker(image.to_owned()));
    }
    if text.starts_with("./") || text == "." {
        return Ok(ActionRef::Local(text.to_owned()));
    }
    let (location, git_ref) = text.rsplit_once('@').ok_or_else(|| {
        invalid(
            path,
            &format!("`{text}` needs a version after `@` (for example `actions/checkout@v4`)"),
        )
    })?;
    if git_ref.is_empty() {
        return Err(invalid(
            path,
            &format!("`{text}` has an empty version after `@`"),
        ));
    }
    let mut parts = location.splitn(3, '/');
    let owner = parts.next().unwrap_or_default();
    let repo = parts.next().unwrap_or_default();
    if owner.is_empty() || repo.is_empty() {
        return Err(invalid(
            path,
            &format!("`{text}` is not `owner/repo@ref`, `./path` or `docker://image`"),
        ));
    }
    let sub_path = parts
        .next()
        .filter(|sub| !sub.is_empty())
        .map(str::to_owned);
    Ok(ActionRef::Remote {
        owner: owner.to_owned(),
        repo: repo.to_owned(),
        path: sub_path,
        git_ref: git_ref.to_owned(),
    })
}

// --- Piezas compartidas -----------------------------------------------------------------------

fn opt_defaults(map: &Mapping, path: &str) -> Result<Defaults, WorkflowError> {
    let Some(value) = get(map, "defaults") else {
        return Ok(Defaults::default());
    };
    let defaults_path = join(path, "defaults");
    let defaults_map = as_mapping(value, &defaults_path)?;
    check_keys(defaults_map, &["run"], &defaults_path)?;
    let Some(run) = get(defaults_map, "run") else {
        return Ok(Defaults::default());
    };
    let run_path = format!("{defaults_path}.run");
    let run_map = as_mapping(run, &run_path)?;
    check_keys(run_map, &["shell", "working-directory"], &run_path)?;
    Ok(Defaults {
        shell: opt_string(run_map, "shell", &run_path)?,
        working_directory: opt_string(run_map, "working-directory", &run_path)?,
    })
}

fn opt_concurrency(map: &Mapping, path: &str) -> Result<Option<Concurrency>, WorkflowError> {
    let Some(value) = get(map, "concurrency") else {
        return Ok(None);
    };
    let conc_path = join(path, "concurrency");
    match value {
        Value::Mapping(conc_map) => {
            check_keys(
                conc_map,
                &["group", "cancel-in-progress", "queue"],
                &conc_path,
            )?;
            let cancel_in_progress = opt_bool_or_expr(conc_map, "cancel-in-progress", &conc_path)?
                .unwrap_or(BoolOrExpr::Literal(false));
            let queue_path = join(&conc_path, "queue");
            let queue = match opt_string(conc_map, "queue", &conc_path)?.as_deref() {
                None | Some("single") => ConcurrencyQueue::Single,
                Some("max") => ConcurrencyQueue::Max,
                Some(_) => return Err(invalid(&queue_path, "expected `single` or `max`")),
            };
            // GitHub rechaza la combinación al validar el workflow; si `cancel-in-progress` es
            // una expresión, se comprueba al evaluarla (`resolve_concurrency`).
            if queue == ConcurrencyQueue::Max && cancel_in_progress == BoolOrExpr::Literal(true) {
                return Err(invalid(
                    &queue_path,
                    "`queue: max` cannot be combined with `cancel-in-progress: true`",
                ));
            }
            Ok(Some(Concurrency {
                group: opt_string(conc_map, "group", &conc_path)?
                    .ok_or_else(|| invalid(&conc_path, "concurrency needs a `group`"))?,
                cancel_in_progress,
                queue,
            }))
        }
        _ => Ok(Some(Concurrency {
            group: scalar_string(value, &conc_path)?,
            cancel_in_progress: BoolOrExpr::Literal(false),
            queue: ConcurrencyQueue::Single,
        })),
    }
}

fn opt_permissions(map: &Mapping, path: &str) -> Result<Option<Permissions>, WorkflowError> {
    let Some(value) = get(map, "permissions") else {
        return Ok(None);
    };
    let perm_path = join(path, "permissions");
    match value {
        Value::String(text) if text == "read-all" => Ok(Some(Permissions::ReadAll)),
        Value::String(text) if text == "write-all" => Ok(Some(Permissions::WriteAll)),
        Value::Mapping(perm_map) => {
            Ok(Some(Permissions::Scoped(string_map(perm_map, &perm_path)?)))
        }
        _ => Err(invalid(
            &perm_path,
            "expected `read-all`, `write-all` or a map of scopes",
        )),
    }
}

pub(crate) fn opt_env(map: &Mapping, key: &str, path: &str) -> Result<Env, WorkflowError> {
    opt_string_map(map, key, path)
}

pub(crate) fn opt_string_map(
    map: &Mapping,
    key: &str,
    path: &str,
) -> Result<IndexMap<String, String>, WorkflowError> {
    match get(map, key) {
        None | Some(Value::Null) => Ok(IndexMap::new()),
        Some(Value::Mapping(inner)) => string_map(inner, &join(path, key)),
        Some(_) => Err(invalid(&join(path, key), "expected a map")),
    }
}

fn string_map(map: &Mapping, path: &str) -> Result<IndexMap<String, String>, WorkflowError> {
    let mut result = IndexMap::new();
    for (key, value) in map {
        let name = key_string(key, path)?;
        let entry_path = format!("{path}.{name}");
        result.insert(name, scalar_string(value, &entry_path)?);
    }
    Ok(result)
}

pub(crate) fn opt_string(
    map: &Mapping,
    key: &str,
    path: &str,
) -> Result<Option<String>, WorkflowError> {
    match get(map, key) {
        None | Some(Value::Null) => Ok(None),
        Some(value) => scalar_string(value, &join(path, key)).map(Some),
    }
}

fn opt_string_list(
    map: &Mapping,
    key: &str,
    path: &str,
) -> Result<Option<Vec<String>>, WorkflowError> {
    match get(map, key) {
        None => Ok(None),
        Some(value) => string_or_list(value, &join(path, key)).map(Some),
    }
}

pub(crate) fn string_or_list(value: &Value, path: &str) -> Result<Vec<String>, WorkflowError> {
    match value {
        Value::Null => Ok(Vec::new()),
        Value::Sequence(items) => items
            .iter()
            .enumerate()
            .map(|(index, item)| scalar_string(item, &format!("{path}[{index}]")))
            .collect(),
        _ => Ok(vec![scalar_string(value, path)?]),
    }
}

pub(crate) fn opt_bool_or_expr(
    map: &Mapping,
    key: &str,
    path: &str,
) -> Result<Option<BoolOrExpr>, WorkflowError> {
    let field_path = join(path, key);
    match get(map, key) {
        None => Ok(None),
        Some(Value::Bool(flag)) => Ok(Some(BoolOrExpr::Literal(*flag))),
        Some(Value::String(text)) if text.contains("${{") => {
            Ok(Some(BoolOrExpr::Expr(text.clone())))
        }
        Some(_) => Err(invalid(
            &field_path,
            "expected `true`, `false` or an expression",
        )),
    }
}

fn opt_number_or_expr(
    map: &Mapping,
    key: &str,
    path: &str,
) -> Result<Option<NumberOrExpr>, WorkflowError> {
    let field_path = join(path, key);
    match get(map, key) {
        None => Ok(None),
        Some(Value::Number(number)) => number
            .as_f64()
            .map(|n| Some(NumberOrExpr::Literal(n)))
            .ok_or_else(|| invalid(&field_path, "number out of range")),
        Some(Value::String(text)) if text.contains("${{") => {
            Ok(Some(NumberOrExpr::Expr(text.clone())))
        }
        Some(_) => Err(invalid(&field_path, "expected a number or an expression")),
    }
}

pub(crate) fn as_bool(value: &Value, path: &str) -> Result<bool, WorkflowError> {
    match value {
        Value::Bool(flag) => Ok(*flag),
        _ => Err(invalid(path, "expected `true` or `false`")),
    }
}

/// Convierte un escalar en el texto que vería Actions: los números y booleanos de YAML llegan a
/// `env` y `with` como cadenas.
pub(crate) fn scalar_string(value: &Value, path: &str) -> Result<String, WorkflowError> {
    match value {
        Value::String(text) => Ok(text.clone()),
        Value::Bool(flag) => Ok(flag.to_string()),
        Value::Number(number) => Ok(number.to_string()),
        Value::Null => Ok(String::new()),
        Value::Sequence(_) | Value::Mapping(_) => Err(invalid(path, "expected a single value")),
        Value::Tagged(tagged) => scalar_string(&tagged.value, path),
    }
}

pub(crate) fn key_string(key: &Value, path: &str) -> Result<String, WorkflowError> {
    match key {
        Value::String(text) => Ok(text.clone()),
        Value::Bool(_) | Value::Number(_) => scalar_string(key, path),
        _ => Err(invalid(path, "map keys must be plain text")),
    }
}

fn to_json(value: &Value, path: &str) -> Result<JsonValue, WorkflowError> {
    serde_json::to_value(value).map_err(|error| {
        invalid(
            path,
            &format!("value cannot be represented as JSON: {error}"),
        )
    })
}

pub(crate) fn as_mapping<'a>(value: &'a Value, path: &str) -> Result<&'a Mapping, WorkflowError> {
    match value {
        Value::Mapping(map) => Ok(map),
        _ => Err(invalid(
            if path.is_empty() { "<root>" } else { path },
            "expected a map",
        )),
    }
}

pub(crate) fn as_sequence<'a>(
    value: &'a Value,
    path: &str,
) -> Result<&'a Vec<Value>, WorkflowError> {
    match value {
        Value::Sequence(items) => Ok(items),
        _ => Err(invalid(path, "expected a list")),
    }
}

pub(crate) fn get<'a>(map: &'a Mapping, key: &str) -> Option<&'a Value> {
    map.get(Value::String(key.to_owned()))
}

pub(crate) fn check_keys(map: &Mapping, allowed: &[&str], path: &str) -> Result<(), WorkflowError> {
    for key in map.keys() {
        let name = key_string(key, path)?;
        if !allowed.contains(&name.as_str()) {
            return Err(invalid(&join(path, &name), "unknown key"));
        }
    }
    Ok(())
}

fn is_valid_identifier(id: &str) -> bool {
    let mut chars = id.chars();
    match chars.next() {
        Some(first) if first.is_ascii_alphabetic() || first == '_' => {}
        _ => return false,
    }
    chars.all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
}

pub(crate) fn join(path: &str, key: &str) -> String {
    if path.is_empty() {
        key.to_owned()
    } else {
        format!("{path}.{key}")
    }
}

pub(crate) fn invalid(path: &str, message: &str) -> WorkflowError {
    WorkflowError::Invalid {
        path: path.to_owned(),
        message: message.to_owned(),
    }
}
