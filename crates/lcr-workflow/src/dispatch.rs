//! Entradas de `workflow_dispatch` (ADR 0015), con las reglas con las que GitHub acepta o
//! rechaza un lanzamiento manual: el workflow tiene que declarar el evento, no se admiten
//! entradas que no declare, las obligatorias sin `default` tienen que venir, y cada valor tiene
//! que encajar con su `type`.
//!
//! Salen dos vistas de los mismos valores, como en GitHub: el contexto `inputs` conserva los
//! booleanos y los números, y `github.event.inputs` los lleva todos como texto.

use indexmap::IndexMap;
use serde_json::{Number, Value as JsonValue};

use crate::{Triggers, WorkflowError, WorkflowInput};

pub const DISPATCH_EVENT: &str = "workflow_dispatch";

/// Tope de entradas de GitHub para `workflow_dispatch`.
pub const MAX_DISPATCH_INPUTS: usize = 25;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InputType {
    String,
    Boolean,
    Number,
    Choice,
    /// El nombre de un entorno del repo. lcr no conoce los entornos, así que se acepta cualquier
    /// texto (GitHub lo valida contra los del repo).
    Environment,
}

impl InputType {
    fn parse(input: &WorkflowInput, path: &str) -> Result<Self, WorkflowError> {
        match input.input_type.as_deref() {
            None | Some("string") => Ok(Self::String),
            Some("boolean") => Ok(Self::Boolean),
            Some("number") => Ok(Self::Number),
            Some("choice") => Ok(Self::Choice),
            Some("environment") => Ok(Self::Environment),
            Some(other) => Err(invalid(
                &format!("{path}.type"),
                format!(
                    "unknown input type `{other}` (expected string, boolean, number, choice or \
                     environment)"
                ),
            )),
        }
    }
}

/// Las entradas ya comprobadas y completadas con sus `default`.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct DispatchInputs {
    /// El contexto `inputs`: booleanos como booleanos y números como números.
    pub context: IndexMap<String, JsonValue>,
    /// `github.event.inputs`: todo como texto, como lo manda GitHub en el evento.
    pub event: IndexMap<String, String>,
}

/// Comprueba las entradas de un lanzamiento manual contra lo que declara el workflow en
/// `on.workflow_dispatch.inputs`. El orden de salida es el de la declaración.
pub fn resolve_dispatch_inputs(
    triggers: &Triggers,
    given: &IndexMap<String, String>,
) -> Result<DispatchInputs, WorkflowError> {
    let Some(filter) = triggers.get(DISPATCH_EVENT) else {
        return Err(invalid(
            "on",
            "the workflow has no `workflow_dispatch` trigger, so it cannot be run by hand",
        ));
    };
    let declared = &filter.inputs;
    let base = format!("on.{DISPATCH_EVENT}.inputs");
    if declared.len() > MAX_DISPATCH_INPUTS {
        return Err(invalid(
            &base,
            format!(
                "{} inputs declared; GitHub allows at most {MAX_DISPATCH_INPUTS}",
                declared.len()
            ),
        ));
    }

    let unexpected: Vec<&str> = given
        .keys()
        .filter(|name| {
            !declared
                .keys()
                .any(|known| known.eq_ignore_ascii_case(name))
        })
        .map(String::as_str)
        .collect();
    if !unexpected.is_empty() {
        return Err(invalid(
            &base,
            format!("unexpected inputs provided: {}", unexpected.join(", ")),
        ));
    }

    let mut resolved = DispatchInputs::default();
    for (name, input) in declared {
        let path = format!("{base}.{name}");
        let input_type = InputType::parse(input, &path)?;
        // GitHub no distingue mayúsculas en los nombres de las entradas.
        let value = given
            .iter()
            .find(|(given_name, _)| given_name.eq_ignore_ascii_case(name))
            .map(|(_, value)| value.as_str());
        let value = match (value, input.default.as_deref()) {
            (Some(value), _) => Some(value),
            (None, Some(default)) => Some(default),
            (None, None) if input.required => {
                return Err(invalid(
                    &path,
                    "required input not provided and it has no default",
                ));
            }
            (None, None) => None,
        };
        let (context, text) = typed_value(input, input_type, value, &path)?;
        resolved.context.insert(name.clone(), context);
        resolved.event.insert(name.clone(), text);
    }
    Ok(resolved)
}

/// El valor en las dos formas. Una entrada sin valor ni `default` queda vacía; un booleano sin
/// valor es `false`, que es lo que GitHub pone en la casilla sin marcar.
fn typed_value(
    input: &WorkflowInput,
    input_type: InputType,
    value: Option<&str>,
    path: &str,
) -> Result<(JsonValue, String), WorkflowError> {
    match input_type {
        InputType::String | InputType::Environment => {
            let text = value.unwrap_or_default().to_owned();
            Ok((JsonValue::String(text.clone()), text))
        }
        InputType::Boolean => {
            let flag = match value.map(str::trim) {
                None | Some("") => false,
                Some(text) if text.eq_ignore_ascii_case("true") => true,
                Some(text) if text.eq_ignore_ascii_case("false") => false,
                Some(other) => {
                    return Err(invalid(
                        path,
                        format!("`{other}` is not a boolean (expected true or false)"),
                    ));
                }
            };
            Ok((JsonValue::Bool(flag), flag.to_string()))
        }
        InputType::Number => match value.map(str::trim) {
            None | Some("") => Ok((JsonValue::String(String::new()), String::new())),
            Some(text) => {
                let number = parse_number(text)
                    .ok_or_else(|| invalid(path, format!("`{text}` is not a number")))?;
                Ok((JsonValue::Number(number), text.to_owned()))
            }
        },
        InputType::Choice => {
            if input.options.is_empty() {
                return Err(invalid(
                    &format!("{path}.options"),
                    "a choice input needs at least one option",
                ));
            }
            // Sin valor ni `default`, el formulario de GitHub deja marcada la primera opción.
            let text = value.unwrap_or(&input.options[0]);
            if !input.options.iter().any(|option| option == text) {
                return Err(invalid(
                    path,
                    format!(
                        "`{text}` is not one of the options ({})",
                        input.options.join(", ")
                    ),
                ));
            }
            Ok((JsonValue::String(text.to_owned()), text.to_owned()))
        }
    }
}

fn parse_number(text: &str) -> Option<Number> {
    if let Ok(integer) = text.parse::<i64>() {
        return Some(Number::from(integer));
    }
    text.parse::<f64>().ok().and_then(Number::from_f64)
}

fn invalid(path: &str, message: impl Into<String>) -> WorkflowError {
    WorkflowError::Invalid {
        path: path.to_owned(),
        message: message.into(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::parse_workflow;
    use serde_json::json;

    const WORKFLOW: &str = "\
on:
  push:
  workflow_dispatch:
    inputs:
      target:
        description: Where to deploy
        required: true
        type: choice
        options: [staging, production]
      dry-run:
        type: boolean
        default: true
      retries:
        type: number
        default: 3
      note:
        description: Free text
      env:
        type: environment
jobs:
  build:
    runs-on: ubuntu-latest
    steps:
      - run: echo hi
";

    fn triggers(yaml: &str) -> Triggers {
        parse_workflow(yaml).map(|workflow| workflow.on).unwrap()
    }

    fn given(pairs: &[(&str, &str)]) -> IndexMap<String, String> {
        pairs
            .iter()
            .map(|(name, value)| ((*name).to_owned(), (*value).to_owned()))
            .collect()
    }

    fn error_of(result: Result<DispatchInputs, WorkflowError>) -> (String, String) {
        match result {
            Err(WorkflowError::Invalid { path, message }) => (path, message),
            other => panic!("expected an invalid error, got {other:?}"),
        }
    }

    #[test]
    fn defaults_fill_the_gaps_and_types_are_kept_in_the_context() {
        let inputs =
            resolve_dispatch_inputs(&triggers(WORKFLOW), &given(&[("target", "staging")])).unwrap();
        assert_eq!(
            JsonValue::from(
                inputs
                    .context
                    .clone()
                    .into_iter()
                    .collect::<serde_json::Map<_, _>>()
            ),
            json!({
                "target": "staging",
                "dry-run": true,
                "retries": 3,
                "note": "",
                "env": "",
            })
        );
        assert_eq!(
            inputs.event,
            given(&[
                ("target", "staging"),
                ("dry-run", "true"),
                ("retries", "3"),
                ("note", ""),
                ("env", ""),
            ])
        );
        // Mismo orden que la declaración.
        let order: Vec<&str> = inputs.context.keys().map(String::as_str).collect();
        assert_eq!(order, ["target", "dry-run", "retries", "note", "env"]);
    }

    #[test]
    fn given_values_win_and_names_ignore_case() {
        let inputs = resolve_dispatch_inputs(
            &triggers(WORKFLOW),
            &given(&[
                ("TARGET", "production"),
                ("dry-run", "FALSE"),
                ("retries", "2.5"),
            ]),
        )
        .unwrap();
        assert_eq!(inputs.context["target"], json!("production"));
        assert_eq!(inputs.context["dry-run"], json!(false));
        assert_eq!(inputs.context["retries"], json!(2.5));
        assert_eq!(inputs.event["dry-run"], "false");
    }

    #[test]
    fn a_missing_required_input_is_rejected_with_its_path() {
        let (path, message) = error_of(resolve_dispatch_inputs(
            &triggers(WORKFLOW),
            &IndexMap::new(),
        ));
        assert_eq!(path, "on.workflow_dispatch.inputs.target");
        assert!(message.contains("required"), "{message}");
    }

    #[test]
    fn unknown_inputs_are_rejected_like_github_does() {
        let (path, message) = error_of(resolve_dispatch_inputs(
            &triggers(WORKFLOW),
            &given(&[("target", "staging"), ("colour", "red"), ("size", "xl")]),
        ));
        assert_eq!(path, "on.workflow_dispatch.inputs");
        assert_eq!(message, "unexpected inputs provided: colour, size");
    }

    #[test]
    fn values_must_fit_their_type() {
        let on = triggers(WORKFLOW);
        let (path, message) = error_of(resolve_dispatch_inputs(&on, &given(&[("target", "qa")])));
        assert_eq!(path, "on.workflow_dispatch.inputs.target");
        assert!(message.contains("staging, production"), "{message}");

        let (path, _) = error_of(resolve_dispatch_inputs(
            &on,
            &given(&[("target", "staging"), ("dry-run", "yes")]),
        ));
        assert_eq!(path, "on.workflow_dispatch.inputs.dry-run");

        let (path, _) = error_of(resolve_dispatch_inputs(
            &on,
            &given(&[("target", "staging"), ("retries", "three")]),
        ));
        assert_eq!(path, "on.workflow_dispatch.inputs.retries");
    }

    #[test]
    fn a_workflow_without_the_trigger_cannot_be_dispatched() {
        let on = triggers("on: push\njobs:\n  a:\n    runs-on: x\n    steps:\n      - run: a\n");
        let (path, message) = error_of(resolve_dispatch_inputs(&on, &IndexMap::new()));
        assert_eq!(path, "on");
        assert!(message.contains("workflow_dispatch"), "{message}");
    }

    #[test]
    fn a_bare_trigger_takes_no_inputs() {
        let on = triggers(
            "on: [push, workflow_dispatch]\njobs:\n  a:\n    runs-on: x\n    steps:\n      - run: a\n",
        );
        assert_eq!(
            resolve_dispatch_inputs(&on, &IndexMap::new()).unwrap(),
            DispatchInputs::default()
        );
        let (_, message) = error_of(resolve_dispatch_inputs(&on, &given(&[("a", "1")])));
        assert!(message.contains("unexpected"), "{message}");
    }

    #[test]
    fn bad_declarations_are_reported() {
        let on = triggers(
            "on:\n  workflow_dispatch:\n    inputs:\n      mode:\n        type: colour\njobs:\n  a:\n    runs-on: x\n    steps:\n      - run: a\n",
        );
        let (path, _) = error_of(resolve_dispatch_inputs(&on, &IndexMap::new()));
        assert_eq!(path, "on.workflow_dispatch.inputs.mode.type");

        let on = triggers(
            "on:\n  workflow_dispatch:\n    inputs:\n      mode:\n        type: choice\njobs:\n  a:\n    runs-on: x\n    steps:\n      - run: a\n",
        );
        let (path, _) = error_of(resolve_dispatch_inputs(&on, &IndexMap::new()));
        assert_eq!(path, "on.workflow_dispatch.inputs.mode.options");
    }

    #[test]
    fn an_optional_choice_without_value_takes_the_first_option() {
        let on = triggers(
            "on:\n  workflow_dispatch:\n    inputs:\n      mode:\n        type: choice\n        options: [fast, slow]\njobs:\n  a:\n    runs-on: x\n    steps:\n      - run: a\n",
        );
        let inputs = resolve_dispatch_inputs(&on, &IndexMap::new()).unwrap();
        assert_eq!(inputs.context["mode"], json!("fast"));
    }
}
