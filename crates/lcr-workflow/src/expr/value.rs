//! Valores del lenguaje de expresiones y sus reglas de conversión.

use indexmap::IndexMap;
use serde_json::Value as JsonValue;

/// Un valor de una expresión `${{ }}`. Los números son siempre `f64`, como en Actions.
#[derive(Debug, Clone, PartialEq)]
pub enum ExprValue {
    Null,
    Bool(bool),
    Number(f64),
    String(String),
    Array(Vec<ExprValue>),
    Object(IndexMap<String, ExprValue>),
}

impl ExprValue {
    pub fn string(text: impl Into<String>) -> Self {
        ExprValue::String(text.into())
    }

    /// Falsos: `false`, `0`, `-0`, `NaN`, `''` y `null`. Arrays y objetos siempre son verdaderos.
    pub fn is_truthy(&self) -> bool {
        match self {
            ExprValue::Null => false,
            ExprValue::Bool(flag) => *flag,
            ExprValue::Number(number) => *number != 0.0 && !number.is_nan(),
            ExprValue::String(text) => !text.is_empty(),
            ExprValue::Array(_) | ExprValue::Object(_) => true,
        }
    }

    /// Conversión a número de Actions: `null` → 0, booleanos → 1/0, cadenas numéricas (también
    /// hexadecimales y con exponente) → su valor, la cadena vacía → 0 y todo lo demás → `NaN`.
    pub fn to_number(&self) -> f64 {
        match self {
            ExprValue::Null => 0.0,
            ExprValue::Bool(flag) => f64::from(u8::from(*flag)),
            ExprValue::Number(number) => *number,
            ExprValue::String(text) => parse_number_text(text),
            ExprValue::Array(_) | ExprValue::Object(_) => f64::NAN,
        }
    }

    /// Texto con el que el valor se interpola en una cadena. Arrays y objetos se escriben como
    /// `Array` / `Object`, igual que hace Actions.
    pub fn to_display_string(&self) -> String {
        match self {
            ExprValue::Null => String::new(),
            ExprValue::Bool(flag) => flag.to_string(),
            ExprValue::Number(number) => format_number(*number),
            ExprValue::String(text) => text.clone(),
            ExprValue::Array(_) => "Array".to_owned(),
            ExprValue::Object(_) => "Object".to_owned(),
        }
    }

    fn kind_rank(&self) -> u8 {
        match self {
            ExprValue::Null => 0,
            ExprValue::Bool(_) => 1,
            ExprValue::Number(_) => 2,
            ExprValue::String(_) => 3,
            ExprValue::Array(_) => 4,
            ExprValue::Object(_) => 5,
        }
    }

    /// Igualdad «floja» de `==`: si los tipos difieren se compara como número; las cadenas sin
    /// distinguir mayúsculas.
    pub fn loose_eq(&self, other: &ExprValue) -> bool {
        if self.kind_rank() != other.kind_rank() {
            let (left, right) = (self.to_number(), other.to_number());
            return left == right;
        }
        match (self, other) {
            (ExprValue::Null, ExprValue::Null) => true,
            (ExprValue::Bool(a), ExprValue::Bool(b)) => a == b,
            (ExprValue::Number(a), ExprValue::Number(b)) => a == b,
            (ExprValue::String(a), ExprValue::String(b)) => eq_ignore_case(a, b),
            // Actions compara arrays y objetos por identidad; aquí no hay identidad, así que se
            // compara su contenido, que da lo mismo en el caso que importa (`x == x`).
            (a, b) => a == b,
        }
    }

    /// Orden de `<`, `<=`, `>` y `>=`. `None` cuando no son comparables (un `NaN` de por medio),
    /// y entonces todas las comparaciones dan `false`.
    pub fn loose_cmp(&self, other: &ExprValue) -> Option<std::cmp::Ordering> {
        match (self, other) {
            (ExprValue::String(a), ExprValue::String(b)) => {
                Some(a.to_lowercase().cmp(&b.to_lowercase()))
            }
            _ => self.to_number().partial_cmp(&other.to_number()),
        }
    }

    /// Acceso a una propiedad sin distinguir mayúsculas; `null` si no existe o no es un objeto.
    pub fn property(&self, name: &str) -> ExprValue {
        match self {
            ExprValue::Object(map) => map
                .iter()
                .find(|(key, _)| eq_ignore_case(key, name))
                .map(|(_, value)| value.clone())
                .unwrap_or(ExprValue::Null),
            _ => ExprValue::Null,
        }
    }

    pub fn to_json(&self) -> JsonValue {
        match self {
            ExprValue::Null => JsonValue::Null,
            ExprValue::Bool(flag) => JsonValue::Bool(*flag),
            ExprValue::Number(number) => {
                if number.fract() == 0.0 && number.abs() < 9.007_199_254_740_992e15 {
                    // Los enteros salen sin `.0`, como en el JSON que genera Actions.
                    JsonValue::from(*number as i64)
                } else {
                    serde_json::Number::from_f64(*number)
                        .map(JsonValue::Number)
                        .unwrap_or(JsonValue::Null)
                }
            }
            ExprValue::String(text) => JsonValue::String(text.clone()),
            ExprValue::Array(items) => JsonValue::Array(items.iter().map(Self::to_json).collect()),
            ExprValue::Object(map) => JsonValue::Object(
                map.iter()
                    .map(|(key, value)| (key.clone(), value.to_json()))
                    .collect(),
            ),
        }
    }
}

impl From<&JsonValue> for ExprValue {
    fn from(value: &JsonValue) -> Self {
        match value {
            JsonValue::Null => ExprValue::Null,
            JsonValue::Bool(flag) => ExprValue::Bool(*flag),
            JsonValue::Number(number) => ExprValue::Number(number.as_f64().unwrap_or(f64::NAN)),
            JsonValue::String(text) => ExprValue::String(text.clone()),
            JsonValue::Array(items) => ExprValue::Array(items.iter().map(Self::from).collect()),
            JsonValue::Object(map) => ExprValue::Object(
                map.iter()
                    .map(|(key, value)| (key.clone(), Self::from(value)))
                    .collect(),
            ),
        }
    }
}

impl From<JsonValue> for ExprValue {
    fn from(value: JsonValue) -> Self {
        Self::from(&value)
    }
}

impl From<&str> for ExprValue {
    fn from(text: &str) -> Self {
        ExprValue::String(text.to_owned())
    }
}

impl From<String> for ExprValue {
    fn from(text: String) -> Self {
        ExprValue::String(text)
    }
}

impl From<bool> for ExprValue {
    fn from(flag: bool) -> Self {
        ExprValue::Bool(flag)
    }
}

impl From<f64> for ExprValue {
    fn from(number: f64) -> Self {
        ExprValue::Number(number)
    }
}

pub(crate) fn eq_ignore_case(a: &str, b: &str) -> bool {
    a.chars()
        .flat_map(char::to_lowercase)
        .eq(b.chars().flat_map(char::to_lowercase))
}

pub(crate) fn format_number(number: f64) -> String {
    if number.is_nan() {
        "NaN".to_owned()
    } else if number.is_infinite() {
        if number > 0.0 {
            "Infinity"
        } else {
            "-Infinity"
        }
        .to_owned()
    } else if number.fract() == 0.0 && number.abs() < 1e15 {
        format!("{}", number as i64)
    } else {
        format!("{number}")
    }
}

pub(crate) fn parse_number_text(text: &str) -> f64 {
    let trimmed = text.trim();
    if trimmed.is_empty() {
        return 0.0;
    }
    let (negative, body) = match trimmed.strip_prefix('-') {
        Some(rest) => (true, rest),
        None => (false, trimmed.strip_prefix('+').unwrap_or(trimmed)),
    };
    let magnitude = if let Some(hex) = body.strip_prefix("0x").or_else(|| body.strip_prefix("0X")) {
        i64::from_str_radix(hex, 16)
            .map(|n| n as f64)
            .unwrap_or(f64::NAN)
    } else if body.eq_ignore_ascii_case("infinity") {
        f64::INFINITY
    } else if body
        .chars()
        .all(|c| c.is_ascii_digit() || matches!(c, '.' | 'e' | 'E' | '+' | '-'))
    {
        body.parse::<f64>().unwrap_or(f64::NAN)
    } else {
        f64::NAN
    };
    if negative { -magnitude } else { magnitude }
}
