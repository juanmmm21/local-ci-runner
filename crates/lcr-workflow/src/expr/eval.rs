//! Evaluación del árbol de una expresión con la semántica de Actions.

use indexmap::IndexMap;

use super::ExprError;
use super::parser::{CompareOp, Expr};
use super::value::ExprValue;

/// Nombres de contexto que existen en Actions. Uno de estos que no se haya rellenado vale `null`
/// (p. ej. `inputs` en un push); cualquier otro nombre es un error, como en GitHub.
const KNOWN_CONTEXTS: &[&str] = &[
    "github", "env", "vars", "job", "jobs", "steps", "runner", "secrets", "strategy", "matrix",
    "needs", "inputs",
];

/// Contextos disponibles para una evaluación, sin distinguir mayúsculas en el nombre.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Contexts {
    values: IndexMap<String, ExprValue>,
    /// Contextos que aquí no existen aunque sean de los conocidos (`secrets` dentro de una
    /// acción compuesta): usarlos es un error, no un valor vacío.
    forbidden: Vec<String>,
}

impl Contexts {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn insert(&mut self, name: &str, value: impl Into<ExprValue>) {
        self.values.insert(name.to_lowercase(), value.into());
    }

    pub fn get(&self, name: &str) -> Option<&ExprValue> {
        self.values.get(&name.to_lowercase())
    }

    /// Quita un contexto y hace que usarlo sea un error, como si no existiera.
    pub fn forbid(&mut self, name: &str) {
        let name = name.to_lowercase();
        self.values.shift_remove(&name);
        if !self.forbidden.contains(&name) {
            self.forbidden.push(name);
        }
    }

    fn is_forbidden(&self, name: &str) -> bool {
        self.forbidden
            .iter()
            .any(|forbidden| forbidden == &name.to_lowercase())
    }
}

/// Cómo va el job hasta este punto, para `success()`, `failure()` y `cancelled()`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum JobStatus {
    #[default]
    Success,
    Failure,
    Cancelled,
    /// Solo en el `if:` de un job: algún job del que depende se saltó o se canceló sin que se
    /// cancelara la ejecución. Ni `success()` ni `failure()` dan verdadero, como en GitHub.
    Skipped,
}

/// Calcula `hashFiles(...)`: depende del sistema de ficheros del workspace, así que lo pone quien
/// ejecuta el job.
pub type HashFilesFn<'a> = &'a dyn Fn(&[String]) -> Result<String, String>;

/// Todo lo que necesita una evaluación.
#[derive(Clone, Copy)]
pub struct EvalEnv<'a> {
    pub contexts: &'a Contexts,
    pub status: JobStatus,
    pub hash_files: Option<HashFilesFn<'a>>,
}

impl<'a> EvalEnv<'a> {
    pub fn new(contexts: &'a Contexts) -> Self {
        Self {
            contexts,
            status: JobStatus::Success,
            hash_files: None,
        }
    }
}

/// Resultado intermedio: tras un `.*` lo que sigue se aplica a cada elemento.
enum Evaluated {
    Value(ExprValue),
    Filtered(Vec<ExprValue>),
}

impl Evaluated {
    fn into_value(self) -> ExprValue {
        match self {
            Evaluated::Value(value) => value,
            Evaluated::Filtered(items) => ExprValue::Array(items),
        }
    }
}

pub fn evaluate(expr: &Expr, env: &EvalEnv<'_>) -> Result<ExprValue, ExprError> {
    eval_node(expr, env).map(Evaluated::into_value)
}

fn eval_node(expr: &Expr, env: &EvalEnv<'_>) -> Result<Evaluated, ExprError> {
    let value = match expr {
        Expr::Literal(value) => value.clone(),
        Expr::Context(name) => match env.contexts.get(name) {
            Some(value) => value.clone(),
            None if env.contexts.is_forbidden(name) => {
                return Err(ExprError::UnknownContext(name.clone()));
            }
            None if KNOWN_CONTEXTS.contains(&name.as_str()) => ExprValue::Null,
            None => return Err(ExprError::UnknownContext(name.clone())),
        },
        Expr::Property(target, name) => {
            return Ok(match eval_node(target, env)? {
                Evaluated::Value(value) => Evaluated::Value(value.property(name)),
                Evaluated::Filtered(items) => Evaluated::Filtered(
                    items
                        .iter()
                        .filter_map(|item| match item {
                            ExprValue::Object(_) => Some(item.property(name)),
                            _ => None,
                        })
                        .filter(|value| *value != ExprValue::Null)
                        .collect(),
                ),
            });
        }
        Expr::Index(target, index) => {
            let index = evaluate(index, env)?;
            return Ok(match eval_node(target, env)? {
                Evaluated::Value(value) => Evaluated::Value(index_value(&value, &index)),
                Evaluated::Filtered(items) => Evaluated::Filtered(
                    items
                        .iter()
                        .map(|item| index_value(item, &index))
                        .filter(|value| *value != ExprValue::Null)
                        .collect(),
                ),
            });
        }
        Expr::Wildcard(target) => {
            let items = match eval_node(target, env)? {
                Evaluated::Value(value) => children(&value),
                Evaluated::Filtered(items) => items.iter().flat_map(children).collect(),
            };
            return Ok(Evaluated::Filtered(items));
        }
        Expr::Not(inner) => ExprValue::Bool(!evaluate(inner, env)?.is_truthy()),
        Expr::Compare(op, left, right) => {
            let (left, right) = (evaluate(left, env)?, evaluate(right, env)?);
            ExprValue::Bool(compare(*op, &left, &right))
        }
        // `&&` y `||` devuelven uno de los operandos, no un booleano: `a || 'por defecto'`.
        Expr::And(left, right) => {
            let left = evaluate(left, env)?;
            if left.is_truthy() {
                evaluate(right, env)?
            } else {
                left
            }
        }
        Expr::Or(left, right) => {
            let left = evaluate(left, env)?;
            if left.is_truthy() {
                left
            } else {
                evaluate(right, env)?
            }
        }
        Expr::Call(name, args) => call(name, args, env)?,
    };
    Ok(Evaluated::Value(value))
}

fn children(value: &ExprValue) -> Vec<ExprValue> {
    match value {
        ExprValue::Array(items) => items.clone(),
        ExprValue::Object(map) => map.values().cloned().collect(),
        _ => Vec::new(),
    }
}

fn index_value(target: &ExprValue, index: &ExprValue) -> ExprValue {
    match (target, index) {
        (ExprValue::Array(items), _) => {
            let position = index.to_number();
            if position.is_nan() || position < 0.0 || position.fract() != 0.0 {
                return ExprValue::Null;
            }
            items
                .get(position as usize)
                .cloned()
                .unwrap_or(ExprValue::Null)
        }
        (ExprValue::Object(_), ExprValue::String(key)) => target.property(key),
        (ExprValue::Object(_), other) => target.property(&other.to_display_string()),
        _ => ExprValue::Null,
    }
}

fn compare(op: CompareOp, left: &ExprValue, right: &ExprValue) -> bool {
    use std::cmp::Ordering;
    match op {
        CompareOp::Eq => left.loose_eq(right),
        CompareOp::Ne => !left.loose_eq(right),
        CompareOp::Lt => left.loose_cmp(right) == Some(Ordering::Less),
        CompareOp::Le => matches!(
            left.loose_cmp(right),
            Some(Ordering::Less | Ordering::Equal)
        ),
        CompareOp::Gt => left.loose_cmp(right) == Some(Ordering::Greater),
        CompareOp::Ge => matches!(
            left.loose_cmp(right),
            Some(Ordering::Greater | Ordering::Equal)
        ),
    }
}

fn call(name: &str, args: &[Expr], env: &EvalEnv<'_>) -> Result<ExprValue, ExprError> {
    let arity = |min: usize, max: usize| -> Result<(), ExprError> {
        if args.len() < min || args.len() > max {
            return Err(ExprError::Arity {
                function: name.to_owned(),
                min,
                max,
                found: args.len(),
            });
        }
        Ok(())
    };
    match name {
        "success" | "failure" | "cancelled" | "always" => {
            arity(0, 0)?;
            Ok(ExprValue::Bool(match name {
                "success" => env.status == JobStatus::Success,
                "failure" => env.status == JobStatus::Failure,
                "cancelled" => env.status == JobStatus::Cancelled,
                _ => true,
            }))
        }
        "contains" => {
            arity(2, 2)?;
            let (search, item) = (evaluate(&args[0], env)?, evaluate(&args[1], env)?);
            Ok(ExprValue::Bool(match &search {
                ExprValue::Array(items) => items.iter().any(|candidate| candidate.loose_eq(&item)),
                _ => search
                    .to_display_string()
                    .to_lowercase()
                    .contains(&item.to_display_string().to_lowercase()),
            }))
        }
        "startswith" | "endswith" => {
            arity(2, 2)?;
            let text = evaluate(&args[0], env)?.to_display_string().to_lowercase();
            let affix = evaluate(&args[1], env)?.to_display_string().to_lowercase();
            Ok(ExprValue::Bool(if name == "startswith" {
                text.starts_with(&affix)
            } else {
                text.ends_with(&affix)
            }))
        }
        "format" => {
            arity(1, usize::MAX)?;
            let template = evaluate(&args[0], env)?.to_display_string();
            let values = args[1..]
                .iter()
                .map(|arg| evaluate(arg, env).map(|value| value.to_display_string()))
                .collect::<Result<Vec<_>, _>>()?;
            format_template(&template, &values).map(ExprValue::String)
        }
        "join" => {
            arity(1, 2)?;
            let target = evaluate(&args[0], env)?;
            let separator = match args.get(1) {
                Some(arg) => evaluate(arg, env)?.to_display_string(),
                None => ",".to_owned(),
            };
            Ok(ExprValue::String(match target {
                ExprValue::Array(items) => items
                    .iter()
                    .map(ExprValue::to_display_string)
                    .collect::<Vec<_>>()
                    .join(&separator),
                other => other.to_display_string(),
            }))
        }
        "tojson" => {
            arity(1, 1)?;
            let value = evaluate(&args[0], env)?;
            serde_json::to_string_pretty(&value.to_json())
                .map(ExprValue::String)
                .map_err(|error| function_error(name, &error.to_string()))
        }
        "fromjson" => {
            arity(1, 1)?;
            let text = evaluate(&args[0], env)?.to_display_string();
            serde_json::from_str::<serde_json::Value>(&text)
                .map(ExprValue::from)
                .map_err(|error| function_error("fromJSON", &format!("invalid JSON: {error}")))
        }
        "hashfiles" => {
            arity(1, usize::MAX)?;
            let patterns = args
                .iter()
                .map(|arg| evaluate(arg, env).map(|value| value.to_display_string()))
                .collect::<Result<Vec<_>, _>>()?;
            let hash_files = env
                .hash_files
                .ok_or_else(|| function_error("hashFiles", "not available outside a job"))?;
            hash_files(&patterns)
                .map(ExprValue::String)
                .map_err(|message| function_error("hashFiles", &message))
        }
        "case" => {
            if args.len() < 3 || args.len().is_multiple_of(2) {
                return Err(function_error(
                    "case",
                    "expects pairs of condition and value followed by a default value",
                ));
            }
            for pair in args[..args.len() - 1].chunks(2) {
                let condition = evaluate(&pair[0], env)?;
                if !matches!(condition, ExprValue::Bool(_)) {
                    return Err(function_error("case", "conditions must be booleans"));
                }
                if condition.is_truthy() {
                    return evaluate(&pair[1], env);
                }
            }
            evaluate(&args[args.len() - 1], env)
        }
        _ => Err(ExprError::UnknownFunction(name.to_owned())),
    }
}

/// `format('{0} y {1}', a, b)`; `{{` y `}}` escriben una llave.
fn format_template(template: &str, values: &[String]) -> Result<String, ExprError> {
    let chars: Vec<char> = template.chars().collect();
    let mut output = String::with_capacity(template.len());
    let mut index = 0;
    while index < chars.len() {
        match chars[index] {
            '{' if chars.get(index + 1) == Some(&'{') => {
                output.push('{');
                index += 2;
            }
            '}' if chars.get(index + 1) == Some(&'}') => {
                output.push('}');
                index += 2;
            }
            '{' => {
                let close = chars[index..]
                    .iter()
                    .position(|c| *c == '}')
                    .ok_or_else(|| function_error("format", "unclosed `{`"))?;
                let digits: String = chars[index + 1..index + close].iter().collect();
                let position: usize = digits.parse().map_err(|_| {
                    function_error(
                        "format",
                        &format!("`{{{digits}}}` is not an argument index"),
                    )
                })?;
                let value = values.get(position).ok_or_else(|| {
                    function_error(
                        "format",
                        &format!("`{{{position}}}` has no matching argument"),
                    )
                })?;
                output.push_str(value);
                index += close + 1;
            }
            '}' => return Err(function_error("format", "unescaped `}`")),
            c => {
                output.push(c);
                index += 1;
            }
        }
    }
    Ok(output)
}

fn function_error(function: &str, message: &str) -> ExprError {
    ExprError::Function {
        function: function.to_owned(),
        message: message.to_owned(),
    }
}
