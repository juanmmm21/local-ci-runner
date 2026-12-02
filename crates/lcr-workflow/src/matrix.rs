//! Expansión de `strategy.matrix` en combinaciones concretas, con las reglas de Actions.

use indexmap::IndexMap;
use serde_json::Value as JsonValue;
use thiserror::Error;

use crate::expr::{EvalEnv, ExprError, ExprValue, evaluate_value};
use crate::model::{Matrix, MatrixDimension, MatrixLiteral};

/// GitHub no deja que una matriz genere más de 256 jobs por ejecución.
pub const MAX_COMBINATIONS: usize = 256;

/// Valores de la matriz para un job concreto, en el orden de las dimensiones.
pub type Combination = IndexMap<String, JsonValue>;

#[derive(Debug, Error, PartialEq)]
pub enum MatrixError {
    #[error("matrix expression: {0}")]
    Expr(#[from] ExprError),
    #[error("matrix: {0}")]
    Shape(String),
    #[error("matrix produces {0} jobs, more than the limit of {MAX_COMBINATIONS}")]
    TooLarge(usize),
}

/// Expande una matriz. Las expresiones (de la matriz entera o de una dimensión) se evalúan con
/// `env`, que normalmente lleva `github`, `needs`, `inputs` y `vars`.
pub fn expand_matrix(matrix: &Matrix, env: &EvalEnv<'_>) -> Result<Vec<Combination>, MatrixError> {
    let literal = match matrix {
        Matrix::Literal(literal) => resolve_dimensions(literal, env)?,
        Matrix::Expr(text) => literal_from_value(&evaluate_value(text, env)?)?,
    };
    expand_literal(&literal)
}

fn resolve_dimensions(
    literal: &MatrixLiteral,
    env: &EvalEnv<'_>,
) -> Result<MatrixLiteral, MatrixError> {
    let mut resolved = literal.clone();
    for (name, dimension) in &mut resolved.dimensions {
        if let MatrixDimension::Expr(text) = dimension {
            match evaluate_value(text, env)?.to_json() {
                JsonValue::Array(values) => *dimension = MatrixDimension::Values(values),
                other => {
                    return Err(MatrixError::Shape(format!(
                        "dimension `{name}` must evaluate to a list, got {other}"
                    )));
                }
            }
        }
    }
    Ok(resolved)
}

/// Una matriz que viene de `fromJSON(...)` tiene la misma forma que la escrita en el YAML.
fn literal_from_value(value: &ExprValue) -> Result<MatrixLiteral, MatrixError> {
    let JsonValue::Object(map) = value.to_json() else {
        return Err(MatrixError::Shape(
            "the expression must evaluate to an object".to_owned(),
        ));
    };
    let mut literal = MatrixLiteral::default();
    for (key, entry) in map {
        match (key.as_str(), entry) {
            ("include", JsonValue::Array(items)) => {
                literal.include = combinations_from(items, "include")?
            }
            ("exclude", JsonValue::Array(items)) => {
                literal.exclude = combinations_from(items, "exclude")?
            }
            (_, JsonValue::Array(values)) => {
                literal
                    .dimensions
                    .insert(key, MatrixDimension::Values(values));
            }
            (_, other) => {
                return Err(MatrixError::Shape(format!(
                    "`{key}` must be a list, got {other}"
                )));
            }
        }
    }
    Ok(literal)
}

fn combinations_from(items: Vec<JsonValue>, field: &str) -> Result<Vec<Combination>, MatrixError> {
    items
        .into_iter()
        .map(|item| match item {
            JsonValue::Object(map) => Ok(map.into_iter().collect()),
            other => Err(MatrixError::Shape(format!(
                "`{field}` entries must be objects, got {other}"
            ))),
        })
        .collect()
}

/// Reglas de la documentación de Actions:
/// 1. producto cartesiano de las dimensiones, con la primera variando más despacio;
/// 2. `exclude` quita las combinaciones que coinciden con todas las claves de una entrada;
/// 3. cada entrada de `include` se añade a todas las combinaciones con las que no choca en un
///    valor original (los valores añadidos sí se pueden pisar); si no encaja en ninguna, es una
///    combinación nueva.
pub fn expand_literal(literal: &MatrixLiteral) -> Result<Vec<Combination>, MatrixError> {
    let mut combinations: Vec<Combination> = Vec::new();
    if !literal.dimensions.is_empty() {
        combinations.push(Combination::new());
        for (name, dimension) in &literal.dimensions {
            let MatrixDimension::Values(values) = dimension else {
                return Err(MatrixError::Shape(format!(
                    "dimension `{name}` was not resolved"
                )));
            };
            let size = combinations.len().saturating_mul(values.len());
            if size > MAX_COMBINATIONS {
                return Err(MatrixError::TooLarge(size));
            }
            combinations = combinations
                .iter()
                .flat_map(|base| {
                    values.iter().map(move |value| {
                        let mut next = base.clone();
                        next.insert(name.clone(), value.clone());
                        next
                    })
                })
                .collect();
        }
    }

    combinations.retain(|combination| {
        !literal.exclude.iter().any(|exclude| {
            exclude
                .iter()
                .all(|(key, value)| combination.get(key) == Some(value))
        })
    });

    let original_keys: Vec<&String> = literal.dimensions.keys().collect();
    let original_count = combinations.len();
    let mut extra: Vec<Combination> = Vec::new();
    for include in &literal.include {
        let mut matched = false;
        for combination in combinations.iter_mut().take(original_count) {
            let compatible = include.iter().all(|(key, value)| {
                !original_keys.contains(&key) || combination.get(key) == Some(value)
            });
            if compatible {
                for (key, value) in include {
                    combination.insert(key.clone(), value.clone());
                }
                matched = true;
            }
        }
        if !matched {
            extra.push(include.clone());
        }
    }
    combinations.extend(extra);

    if combinations.len() > MAX_COMBINATIONS {
        return Err(MatrixError::TooLarge(combinations.len()));
    }
    if combinations.is_empty() {
        return Err(MatrixError::Shape("the matrix produces no jobs".to_owned()));
    }
    Ok(combinations)
}

/// Sufijo que GitHub añade al nombre del job: `build (ubuntu-latest, 3.13)`.
pub fn combination_label(combination: &Combination) -> String {
    combination
        .values()
        .map(|value| match value {
            JsonValue::String(text) => text.clone(),
            other => ExprValue::from(other).to_display_string(),
        })
        .collect::<Vec<_>>()
        .join(", ")
}
