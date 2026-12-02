//! Lenguaje de expresiones `${{ }}` de GitHub Actions.
//!
//! - [`parse_expression`] convierte el texto de una expresión en su árbol.
//! - [`render`] interpola todas las `${{ }}` de una cadena (`env`, `with`, `run`…).
//! - [`evaluate_value`] devuelve el valor tal cual si la cadena es una sola expresión (lo que
//!   necesitan `strategy.matrix: ${{ fromJSON(...) }}` o `runs-on: ${{ matrix.os }}`).
//! - [`evaluate_condition`] evalúa un `if:` con el `success() &&` implícito de Actions.

mod eval;
mod parser;
mod value;

use thiserror::Error;

pub use eval::{Contexts, EvalEnv, HashFilesFn, JobStatus, evaluate};
pub use parser::{CompareOp, Expr, parse_expression};
pub use value::ExprValue;

#[derive(Debug, Clone, PartialEq, Error)]
pub enum ExprError {
    #[error("syntax error at column {column}: {message}")]
    Syntax { column: usize, message: String },
    #[error("unrecognized named-value: `{0}`")]
    UnknownContext(String),
    #[error("unknown function `{0}`")]
    UnknownFunction(String),
    #[error("`{function}` takes {} arguments, got {found}", arity_text(*.min, *.max))]
    Arity {
        function: String,
        min: usize,
        max: usize,
        found: usize,
    },
    #[error("{function}: {message}")]
    Function { function: String, message: String },
    #[error("`${{{{` without a closing `}}}}`")]
    UnterminatedTemplate,
}

fn arity_text(min: usize, max: usize) -> String {
    match (min, max) {
        (min, max) if min == max => min.to_string(),
        (min, usize::MAX) => format!("at least {min}"),
        (min, max) => format!("{min} to {max}"),
    }
}

/// Un trozo de una cadena con plantillas.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Segment {
    Text(String),
    /// El texto de dentro de `${{ }}`, sin las llaves.
    Expr(String),
}

/// Parte una cadena en texto literal y expresiones. Un `}}` dentro de una cadena entre comillas
/// de la expresión no la cierra.
pub fn split_template(text: &str) -> Result<Vec<Segment>, ExprError> {
    let mut segments = Vec::new();
    let mut rest = text;
    while let Some(start) = rest.find("${{") {
        if start > 0 {
            segments.push(Segment::Text(rest[..start].to_owned()));
        }
        let body = &rest[start + 3..];
        let end = find_expression_end(body).ok_or(ExprError::UnterminatedTemplate)?;
        segments.push(Segment::Expr(body[..end].trim().to_owned()));
        rest = &body[end + 2..];
    }
    if !rest.is_empty() {
        segments.push(Segment::Text(rest.to_owned()));
    }
    Ok(segments)
}

fn find_expression_end(body: &str) -> Option<usize> {
    let bytes = body.as_bytes();
    let mut in_string = false;
    let mut index = 0;
    while index < bytes.len() {
        match bytes[index] {
            // `''` dentro de una cadena son dos cambios de estado seguidos: se queda dentro.
            b'\'' => in_string = !in_string,
            b'}' if !in_string && bytes.get(index + 1) == Some(&b'}') => return Some(index),
            _ => {}
        }
        index += 1;
    }
    None
}

/// Interpola todas las expresiones de una cadena.
pub fn render(text: &str, env: &EvalEnv<'_>) -> Result<String, ExprError> {
    let mut output = String::with_capacity(text.len());
    for segment in split_template(text)? {
        match segment {
            Segment::Text(literal) => output.push_str(&literal),
            Segment::Expr(source) => {
                let value = evaluate(&parse_expression(&source)?, env)?;
                output.push_str(&value.to_display_string());
            }
        }
    }
    Ok(output)
}

/// Si la cadena es exactamente una `${{ }}` (con espacios alrededor como mucho) devuelve su valor
/// sin convertirlo a texto; si no, la cadena interpolada.
pub fn evaluate_value(text: &str, env: &EvalEnv<'_>) -> Result<ExprValue, ExprError> {
    if let Some(source) = single_expression(text)? {
        return evaluate(&parse_expression(&source)?, env);
    }
    render(text, env).map(ExprValue::String)
}

/// Evalúa un `if:`. Sin `${{ }}` el texto entero es la expresión; si no llama a ninguna función
/// de estado lleva un `success() &&` delante, como en Actions. Ojo, igual que en GitHub: texto
/// mezclado con `${{ }}` (`if: ${{ a }} && b`) es una cadena, y una cadena no vacía es verdadera.
pub fn evaluate_condition(condition: Option<&str>, env: &EvalEnv<'_>) -> Result<bool, ExprError> {
    let Some(condition) = condition.map(str::trim).filter(|text| !text.is_empty()) else {
        return Ok(env.status == JobStatus::Success);
    };
    let source = match single_expression(condition)? {
        Some(source) => source,
        None if condition.contains("${{") => return Ok(!render(condition, env)?.is_empty()),
        None => condition.to_owned(),
    };
    let expr = parse_expression(&source)?;
    let value = evaluate(&expr, env)?;
    if expr.uses_status_function() {
        Ok(value.is_truthy())
    } else {
        Ok(env.status == JobStatus::Success && value.is_truthy())
    }
}

fn single_expression(text: &str) -> Result<Option<String>, ExprError> {
    let trimmed = text.trim();
    if !trimmed.starts_with("${{") {
        return Ok(None);
    }
    match split_template(trimmed)?.as_slice() {
        [Segment::Expr(source)] => Ok(Some(source.clone())),
        _ => Ok(None),
    }
}
