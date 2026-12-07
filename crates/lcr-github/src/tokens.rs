use std::collections::HashMap;
use std::sync::Arc;

use tokio::sync::Mutex;

use crate::{AccessToken, GithubApp, GithubError, InstallationToken, TokenRequest};

/// Un token de instalación dura una hora; se renueva cuando le quedan menos de 5 minutos para
/// que una llamada larga (subir un log enorme) no se quede a medias con el token caducado.
pub const RENEW_MARGIN_SECS: u64 = 5 * 60;

/// Tokens de instalación de la App (los que usa el propio runner para los checks y el sondeo),
/// uno por instalación y renovados solos. Los de los jobs no pasan por aquí: son de un solo uso.
#[derive(Debug)]
pub struct InstallationTokens {
    app: Arc<GithubApp>,
    // Un Mutex de tokio, que se mantiene durante la petición: si diez tareas piden el token a la
    // vez cuando ha caducado, solo una va a GitHub.
    cache: Mutex<HashMap<u64, InstallationToken>>,
}

impl InstallationTokens {
    pub fn new(app: Arc<GithubApp>) -> Self {
        Self {
            app,
            cache: Mutex::new(HashMap::new()),
        }
    }

    pub async fn token(&self, installation_id: u64) -> Result<AccessToken, GithubError> {
        let mut cache = self.cache.lock().await;
        if let Some(cached) = cache.get(&installation_id)
            && cached.is_fresh(self.app.now(), RENEW_MARGIN_SECS)
        {
            return Ok(cached.token.clone());
        }
        let fresh = self
            .app
            .create_installation_token(installation_id, &TokenRequest::default())
            .await?;
        let token = fresh.token.clone();
        cache.insert(installation_id, fresh);
        Ok(token)
    }

    /// Olvida el token de una instalación, p. ej. si GitHub lo ha rechazado con un 401.
    pub async fn forget(&self, installation_id: u64) {
        self.cache.lock().await.remove(&installation_id);
    }
}
