//! `ACTIONS_RUNTIME_TOKEN`: las acciones lo mandan como `Bearer` y las de artefactos lo
//! decodifican (sin verificarlo) para sacar los ids de la ejecución y del job del claim `scp`.

use std::time::{SystemTime, UNIX_EPOCH};

use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use serde_json::json;

use crate::ResultsError;

/// `n` bytes aleatorios del sistema en hexadecimal.
pub(crate) fn random_hex(bytes: usize) -> Result<String, ResultsError> {
    let mut buffer = vec![0u8; bytes];
    getrandom::fill(&mut buffer).map_err(|error| ResultsError::Random(error.to_string()))?;
    Ok(hex(&buffer))
}

pub(crate) fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|byte| format!("{byte:02x}")).collect()
}

/// Token con forma de JWT para un job. La «firma» son 256 bits aleatorios: el servidor no la
/// verifica, solo acepta tokens que él ha emitido y que siguen vivos, así que basta con que no
/// se pueda adivinar.
pub fn issue_token(run_backend_id: &str, job_backend_id: &str) -> Result<String, ResultsError> {
    let issued_at = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |elapsed| elapsed.as_secs());
    let header = json!({ "alg": "HS256", "typ": "JWT" });
    let claims = json!({
        "iss": "lcr",
        "iat": issued_at,
        "scp": format!("Actions.Results:{run_backend_id}:{job_backend_id}"),
    });
    let signature = random_hex(32)?;
    Ok(format!(
        "{}.{}.{}",
        URL_SAFE_NO_PAD.encode(header.to_string()),
        URL_SAFE_NO_PAD.encode(claims.to_string()),
        URL_SAFE_NO_PAD.encode(signature),
    ))
}

/// Ids de ejecución y de job del token, leídos como lo hace `@actions/artifact`.
pub fn backend_ids(token: &str) -> Option<(String, String)> {
    let payload = token.split('.').nth(1)?;
    let claims: serde_json::Value =
        serde_json::from_slice(&URL_SAFE_NO_PAD.decode(payload).ok()?).ok()?;
    claims["scp"].as_str()?.split(' ').find_map(|scope| {
        let mut parts = scope.split(':');
        match (parts.next(), parts.next(), parts.next(), parts.next()) {
            (Some("Actions.Results"), Some(run), Some(job), None) => {
                Some((run.to_owned(), job.to_owned()))
            }
            _ => None,
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tokens_carry_the_backend_ids_and_never_repeat() {
        let first = issue_token("run-1", "job-a").expect("token");
        let second = issue_token("run-1", "job-a").expect("token");
        assert_ne!(first, second);
        assert_eq!(first.split('.').count(), 3);
        assert_eq!(
            backend_ids(&first),
            Some(("run-1".to_owned(), "job-a".to_owned()))
        );
    }

    #[test]
    fn scopes_are_read_like_the_artifact_client() {
        let encode = |claims: serde_json::Value| {
            format!("e30.{}.sig", URL_SAFE_NO_PAD.encode(claims.to_string()))
        };
        let token = encode(json!({
            "scp": "Actions.ExampleScope Actions.Results:ce7f54c7:ca395085"
        }));
        assert_eq!(
            backend_ids(&token),
            Some(("ce7f54c7".to_owned(), "ca395085".to_owned()))
        );
        assert_eq!(
            backend_ids(&encode(json!({ "scp": "Actions.Results:a" }))),
            None
        );
        assert_eq!(backend_ids(&encode(json!({ "sub": "x" }))), None);
        assert_eq!(backend_ids("not-a-token"), None);
    }
}
