use std::collections::BTreeMap;

/// Un token de GitHub. `Debug` no lo enseña para que no acabe en un log por descuido.
#[derive(Clone, PartialEq, Eq)]
pub struct AccessToken(String);

impl AccessToken {
    pub fn new(token: impl Into<String>) -> Self {
        Self(token.into())
    }

    /// El valor real, solo para la cabecera `Authorization` o para entregarlo al job.
    pub fn expose(&self) -> &str {
        &self.0
    }
}

impl std::fmt::Debug for AccessToken {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("AccessToken([redacted])")
    }
}

/// Token de instalación tal como lo devuelve GitHub.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InstallationToken {
    pub token: AccessToken,
    /// Segundos Unix.
    pub expires_at: u64,
    /// Permisos que GitHub ha concedido de verdad (`contents` → `read`...).
    pub permissions: BTreeMap<String, String>,
}

impl InstallationToken {
    /// ¿Sigue valiendo al menos `margin` segundos más?
    pub fn is_fresh(&self, now: u64, margin: u64) -> bool {
        now.saturating_add(margin) < self.expires_at
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn debug_hides_the_token() {
        let token = AccessToken::new("ghs_secret");
        assert_eq!(format!("{token:?}"), "AccessToken([redacted])");
        assert_eq!(token.expose(), "ghs_secret");
    }

    #[test]
    fn a_token_is_fresh_only_with_margin_left() {
        let token = InstallationToken {
            token: AccessToken::new("t"),
            expires_at: 1_000,
            permissions: BTreeMap::new(),
        };
        assert!(token.is_fresh(600, 300));
        assert!(!token.is_fresh(700, 300));
        assert!(!token.is_fresh(1_000, 0));
    }
}
