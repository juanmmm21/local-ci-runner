use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

use jsonwebtoken::{Algorithm, EncodingKey, Header};
use serde::Serialize;

use crate::GithubError;

/// Reloj en segundos Unix. Inyectable para probar la renovación de tokens sin esperar.
pub type Clock = Arc<dyn Fn() -> u64 + Send + Sync>;

/// GitHub rechaza JWT de App que duren más de 10 minutos; con 9 queda margen para relojes que
/// adelanten un poco.
pub const APP_JWT_LIFETIME_SECS: u64 = 9 * 60;

/// GitHub recomienda antedatar `iat` 60 s por si el reloj del PC va por delante del suyo.
const CLOCK_DRIFT_SECS: u64 = 60;

pub fn system_clock() -> Clock {
    Arc::new(|| {
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|elapsed| elapsed.as_secs())
            .unwrap_or(0)
    })
}

/// Identidad de la GitHub App: su id (o client id, que GitHub también acepta como `iss`) y su
/// clave privada ya cargada.
#[derive(Clone)]
pub struct AppCredentials {
    issuer: String,
    key: EncodingKey,
}

impl std::fmt::Debug for AppCredentials {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("AppCredentials")
            .field("issuer", &self.issuer)
            .field("key", &"[redacted]")
            .finish()
    }
}

#[derive(Serialize)]
struct AppClaims<'a> {
    iat: u64,
    exp: u64,
    iss: &'a str,
}

impl AppCredentials {
    /// `pem` es el `.pem` que GitHub da al crear la clave de la App (PKCS#1 o PKCS#8).
    pub fn from_pem(issuer: impl Into<String>, pem: &[u8]) -> Result<Self, GithubError> {
        let issuer = issuer.into().trim().to_owned();
        if issuer.is_empty() {
            return Err(GithubError::EmptyAppId);
        }
        let key = EncodingKey::from_rsa_pem(pem).map_err(GithubError::InvalidPrivateKey)?;
        Ok(Self { issuer, key })
    }

    pub fn issuer(&self) -> &str {
        &self.issuer
    }

    /// JWT RS256 con el que la App se presenta ante `/app/...`; `now` en segundos Unix.
    pub fn app_jwt(&self, now: u64) -> Result<String, GithubError> {
        let claims = AppClaims {
            iat: now.saturating_sub(CLOCK_DRIFT_SECS),
            exp: now.saturating_add(APP_JWT_LIFETIME_SECS),
            iss: &self.issuer,
        };
        jsonwebtoken::encode(&Header::new(Algorithm::RS256), &claims, &self.key)
            .map_err(GithubError::Signing)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use jsonwebtoken::{DecodingKey, Validation};
    use serde::Deserialize;

    const KEY: &[u8] = include_bytes!("../tests/fixtures/test-only-app-key.pem");
    const PUBLIC_KEY: &[u8] = include_bytes!("../tests/fixtures/test-only-app-key.pub.pem");

    #[derive(Deserialize)]
    struct Claims {
        iat: u64,
        exp: u64,
        iss: String,
    }

    #[test]
    fn the_app_jwt_is_rs256_backdated_and_short_lived() {
        let credentials = AppCredentials::from_pem("123456", KEY).unwrap();
        let now = 1_800_000_000;
        let jwt = credentials.app_jwt(now).unwrap();

        let header = jsonwebtoken::decode_header(&jwt).unwrap();
        assert_eq!(header.alg, Algorithm::RS256);

        let mut validation = Validation::new(Algorithm::RS256);
        validation.validate_exp = false;
        validation.set_required_spec_claims(&["iss"]);
        let decoded = jsonwebtoken::decode::<Claims>(
            &jwt,
            &DecodingKey::from_rsa_pem(PUBLIC_KEY).unwrap(),
            &validation,
        )
        .unwrap();
        assert_eq!(decoded.claims.iss, "123456");
        assert_eq!(decoded.claims.iat, now - 60);
        assert_eq!(decoded.claims.exp, now + 540);
        assert!(decoded.claims.exp - decoded.claims.iat <= 600);
    }

    #[test]
    fn a_bad_key_or_an_empty_id_is_an_error_not_a_panic() {
        assert!(matches!(
            AppCredentials::from_pem("1", b"not a key"),
            Err(GithubError::InvalidPrivateKey(_))
        ));
        assert!(matches!(
            AppCredentials::from_pem("  ", KEY),
            Err(GithubError::EmptyAppId)
        ));
    }

    #[test]
    fn debug_never_prints_the_key() {
        let credentials = AppCredentials::from_pem("42", KEY).unwrap();
        let shown = format!("{credentials:?}");
        assert!(shown.contains("42"));
        assert!(shown.contains("[redacted]"));
        assert!(!shown.contains("PRIVATE"));
    }
}
