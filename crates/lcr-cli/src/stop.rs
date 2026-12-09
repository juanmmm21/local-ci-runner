//! Las señales que paran `lcr run` y `lcr daemon`. Ctrl+C (SIGINT) en la terminal y SIGTERM, que
//! es lo que manda systemd al parar el servicio, hacen lo mismo: la primera cancela lo que corre
//! y deja que se cierre limpio; la segunda sale en el acto.

use std::fmt;

/// Qué señal pidió parar.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StopSignal {
    Interrupt,
    Terminate,
}

impl StopSignal {
    /// Código de salida de un proceso que muere por la señal (128 + número), como haría la shell.
    pub fn exit_code(self) -> i32 {
        match self {
            Self::Interrupt => 130,
            Self::Terminate => 143,
        }
    }

    /// Cómo se pide la salida inmediata, para el aviso de la primera señal.
    pub fn again_hint(self) -> &'static str {
        match self {
            Self::Interrupt => "Ctrl+C again to quit now",
            Self::Terminate => "SIGTERM again to quit now",
        }
    }
}

impl fmt::Display for StopSignal {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(match self {
            Self::Interrupt => "SIGINT",
            Self::Terminate => "SIGTERM",
        })
    }
}

/// Escucha de las dos señales. Se crea al arrancar, antes de cualquier trabajo: desde ese momento
/// SIGTERM ya no mata el proceso por las bravas, sino que llega aquí.
pub struct StopSignals {
    #[cfg(unix)]
    terminate: tokio::signal::unix::Signal,
}

impl StopSignals {
    /// Hay que llamarla dentro del runtime de tokio.
    pub fn listen() -> Result<Self, String> {
        #[cfg(unix)]
        {
            let terminate =
                tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
                    .map_err(|problem| format!("cannot listen for SIGTERM: {problem}"))?;
            Ok(Self { terminate })
        }
        #[cfg(not(unix))]
        {
            Ok(Self {})
        }
    }

    /// Espera a la siguiente señal. `None` si ya no se puede escuchar ninguna: entonces no
    /// llegará nunca otra, y quien espera debe seguir su camino sin parar nada.
    pub async fn next(&mut self) -> Option<StopSignal> {
        #[cfg(unix)]
        {
            tokio::select! {
                interrupt = tokio::signal::ctrl_c() => interrupt.ok().map(|()| StopSignal::Interrupt),
                terminate = self.terminate.recv() => terminate.map(|()| StopSignal::Terminate),
            }
        }
        #[cfg(not(unix))]
        {
            tokio::signal::ctrl_c()
                .await
                .ok()
                .map(|()| StopSignal::Interrupt)
        }
    }
}

/// Lanza la tarea que vigila las señales: la primera llama a `first` (que avisa y cancela) y la
/// segunda sale del proceso con el código de esa señal.
pub fn on_stop<F>(mut signals: StopSignals, first: F)
where
    F: FnOnce(StopSignal) + Send + 'static,
{
    tokio::spawn(async move {
        let Some(signal) = signals.next().await else {
            return;
        };
        first(signal);
        if let Some(again) = signals.next().await {
            // Los contenedores que queden los borra `remove_orphans` en el siguiente arranque.
            std::process::exit(again.exit_code());
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn exit_codes_follow_the_shell_convention() {
        assert_eq!(StopSignal::Interrupt.exit_code(), 128 + 2);
        assert_eq!(StopSignal::Terminate.exit_code(), 128 + 15);
        assert_eq!(StopSignal::Terminate.to_string(), "SIGTERM");
        assert!(StopSignal::Terminate.again_hint().contains("SIGTERM"));
    }

    #[cfg(unix)]
    #[tokio::test(flavor = "current_thread")]
    async fn sigterm_is_caught_instead_of_killing_the_process() {
        let mut signals = StopSignals::listen().expect("listen");
        // Sin `unsafe` no hay `libc::kill`: la señal la manda la orden del sistema.
        let status = std::process::Command::new("kill")
            .args(["-TERM", &std::process::id().to_string()])
            .status()
            .expect("kill");
        assert!(status.success());
        let received = tokio::time::timeout(std::time::Duration::from_secs(5), signals.next())
            .await
            .expect("signal in time");
        assert_eq!(received, Some(StopSignal::Terminate));
    }
}
