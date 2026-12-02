//! Ejecución de un paso `run` ya preparado dentro del contenedor del job.

use crate::container::{ExecError, ExecRequest, JobContainer, OutputLine, OutputStream};
use crate::context::{EVENT_PATH, PreparedStep, RunInfo};

/// Resultado de un paso: su código de salida y el log completo.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StepRun {
    pub exit_code: i64,
    pub log: Vec<OutputLine>,
}

impl StepRun {
    pub fn succeeded(&self) -> bool {
        self.exit_code == 0
    }
}

/// Deja en el contenedor lo que un job espera encontrar antes del primer paso (el JSON del
/// evento en `GITHUB_EVENT_PATH`).
pub async fn prepare_job_files(container: &JobContainer, run: &RunInfo) -> Result<(), ExecError> {
    let event = serde_json::to_vec_pretty(&run.event).map_err(|error| ExecError::WriteFile {
        path: EVENT_PATH.to_owned(),
        reason: error.to_string(),
    })?;
    container.write_file(EVENT_PATH, &event, 0o644).await
}

/// Escribe el script del paso y lo lanza con su shell. `on_line` recibe la salida en directo; el
/// log entero vuelve también en el resultado.
pub async fn run_step(
    container: &JobContainer,
    step: &PreparedStep,
    mut on_line: impl FnMut(&OutputLine),
) -> Result<StepRun, ExecError> {
    let env: Vec<(String, String)> = step
        .env
        .iter()
        .map(|(key, value)| (key.clone(), value.clone()))
        .collect();
    let mut log = Vec::new();

    // Docker daría un error de `chdir` poco claro; GitHub falla el paso diciendo qué directorio
    // falta, y eso es lo que se reproduce.
    let check = [
        "test".to_owned(),
        "-d".to_owned(),
        step.working_directory.clone(),
    ];
    let exists = container
        .exec(
            &ExecRequest {
                argv: &check,
                env: &[],
                working_dir: "/",
            },
            |_| {},
        )
        .await?;
    if exists != 0 {
        let line = OutputLine {
            stream: OutputStream::Stderr,
            text: format!(
                "working directory `{}` does not exist",
                step.working_directory
            ),
        };
        on_line(&line);
        log.push(line);
        return Ok(StepRun { exit_code: 1, log });
    }

    container
        .write_file(&step.script_path, step.script.as_bytes(), 0o755)
        .await?;
    let exit_code = container
        .exec(
            &ExecRequest {
                argv: &step.argv,
                env: &env,
                working_dir: &step.working_directory,
            },
            |line| {
                on_line(&line);
                log.push(line);
            },
        )
        .await?;
    Ok(StepRun { exit_code, log })
}
