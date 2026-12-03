//! Ejecución de un paso `run` ya preparado dentro del contenedor del job: ficheros de comandos,
//! comandos de flujo en el log y enmascarado.

use crate::container::{ExecError, ExecRequest, FileToWrite, JobContainer};
use crate::context::{EVENT_PATH, PreparedStep, RUNNER_TEMP_DIR, RunInfo};
use crate::file_commands::{FileCommand, FileCommands};
use crate::workflow_commands::{Annotation, AnnotationLevel, CommandProcessor, LogEntry, Masker};

/// Tope de lo que se lee de los ficheros de comandos de un paso. GitHub no pone uno general
/// (solo el del resumen), pero aquí se leen en memoria y un paso no puede tumbar el runner.
pub const FILE_COMMANDS_READ_LIMIT: usize = 64 * 1024 * 1024;

/// Envoltorio del proceso del paso: apunta su PID y se convierte en él con `exec`, para que
/// [`kill_step`] sepa qué árbol matar. Docker no tiene forma de matar un `exec` desde fuera. Si
/// no puede escribir el PID el paso corre igual: solo se pierde poder matarlo antes de que acabe
/// el job.
const PID_WRAPPER: &str = r#"echo $$ > "$0" 2>/dev/null; exec "$@""#;

/// Mata el proceso de un paso y todos sus descendientes. Primero los para (`STOP`) para que no
/// sigan creando hijos mientras se recorre el árbol; `children` de `/proc` lo trae el kernel de
/// cualquier distribución corriente.
const KILL_TREE: &str = r#"pid=$(cat "$0" 2>/dev/null) || exit 0
kill_tree() {
  kill -STOP "$1" 2>/dev/null
  for child in $(cat /proc/"$1"/task/*/children 2>/dev/null); do kill_tree "$child"; done
  kill -KILL "$1" 2>/dev/null
}
[ -n "$pid" ] && kill_tree "$pid"
exit 0"#;

fn pid_path(slot: usize) -> String {
    format!("{RUNNER_TEMP_DIR}/step-{slot}.pid")
}

/// Mata lo que quede vivo del paso del hueco `slot` (ver [`crate::StepPhase::slot`]) por tiempo
/// agotado o cancelación. Si el paso ya terminó no hace nada.
pub async fn kill_step(container: &JobContainer, slot: usize) -> Result<(), ExecError> {
    let argv = [
        "sh".to_owned(),
        "-c".to_owned(),
        KILL_TREE.to_owned(),
        pid_path(slot),
    ];
    container
        .exec(
            &ExecRequest {
                argv: &argv,
                env: &[],
                working_dir: "/",
            },
            |_| {},
        )
        .await?;
    Ok(())
}

/// Resultado de un paso.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StepRun {
    pub exit_code: i64,
    /// Log ya procesado y enmascarado.
    pub log: Vec<LogEntry>,
    /// Lo que dejó en sus ficheros de comandos (con las salidas y el estado del `set-output` y
    /// `save-state` antiguos incluidos; si coinciden, manda el fichero). El resumen va
    /// enmascarado.
    pub commands: FileCommands,
    /// Algún comando falló (fichero mal escrito, comando desactivado): el paso falla aunque el
    /// proceso termine con 0, como en GitHub.
    pub command_failed: bool,
}

impl StepRun {
    pub fn succeeded(&self) -> bool {
        self.exit_code == 0 && !self.command_failed
    }

    /// Anotaciones del paso para el check run.
    pub fn annotations(&self) -> impl Iterator<Item = &Annotation> {
        self.log.iter().filter_map(|entry| match entry {
            LogEntry::Annotation(annotation) => Some(annotation),
            _ => None,
        })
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

/// Escribe el script del paso (si es un `run`) y sus ficheros de comandos vacíos, lo lanza y lee
/// después lo que dejó. `on_entry` recibe el log procesado en directo; entero vuelve también en
/// el resultado. `masker` es del job: las máscaras de este paso valen para los siguientes.
pub async fn run_step(
    container: &JobContainer,
    step: &PreparedStep,
    masker: &mut Masker,
    mut on_entry: impl FnMut(&LogEntry),
) -> Result<StepRun, ExecError> {
    let env: Vec<(String, String)> = step
        .env
        .iter()
        .map(|(key, value)| (key.clone(), value.clone()))
        .collect();
    let mut log = Vec::new();
    let mut push = |entry: LogEntry, log: &mut Vec<LogEntry>| {
        on_entry(&entry);
        log.push(entry);
    };
    for message in &step.messages {
        push(message.clone(), &mut log);
    }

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
        let message = format!(
            "working directory `{}` does not exist",
            masker.mask(&step.working_directory)
        );
        push(
            LogEntry::Annotation(Annotation::runner(AnnotationLevel::Error, message)),
            &mut log,
        );
        return Ok(StepRun {
            exit_code: 1,
            log,
            commands: FileCommands::default(),
            command_failed: false,
        });
    }

    let command_paths: Vec<String> = FileCommand::ALL
        .iter()
        .map(|command| command.path(step.slot))
        .collect();
    let mut files: Vec<FileToWrite<'_>> = step
        .script
        .iter()
        .map(|script| FileToWrite {
            path: &script.path,
            contents: script.contents.as_bytes(),
            mode: 0o755,
        })
        .collect();
    // Escribibles por cualquiera: si un paso cambia de usuario con `sudo -u`, tiene que poder
    // seguir usando `GITHUB_ENV` y compañía.
    files.extend(command_paths.iter().map(|path| FileToWrite {
        path,
        contents: b"",
        mode: 0o666,
    }));
    container.write_files(&files).await?;

    let mut argv = vec![
        "sh".to_owned(),
        "-c".to_owned(),
        PID_WRAPPER.to_owned(),
        pid_path(step.slot),
    ];
    argv.extend(step.argv.iter().cloned());
    let mut processor = CommandProcessor::new(masker);
    let exit_code = container
        .exec(
            &ExecRequest {
                argv: &argv,
                env: &env,
                working_dir: &step.working_directory,
            },
            |line| {
                for entry in processor.process(line) {
                    push(entry, &mut log);
                }
            },
        )
        .await?;

    // Se leen aunque el paso haya fallado: lo escrito antes del fallo vale, como en GitHub.
    let written = container
        .read_dir_files(&FileCommand::dir(step.slot), FILE_COMMANDS_READ_LIMIT)
        .await?;
    let (file_commands, errors) = FileCommands::parse(&written);
    for error in errors {
        processor.fail();
        push(
            LogEntry::Annotation(Annotation::runner(
                AnnotationLevel::Error,
                format!("unable to process file command: {error}"),
            )),
            &mut log,
        );
    }

    let FileCommands {
        env,
        outputs,
        path,
        summary,
        state,
    } = file_commands;
    let mut all_outputs = processor.outputs().clone();
    all_outputs.extend(outputs);
    let mut all_state = processor.state().clone();
    all_state.extend(state);
    let command_failed = processor.failed();
    let commands = FileCommands {
        env,
        outputs: all_outputs,
        path,
        summary: summary.map(|summary| masker.mask(&summary)),
        state: all_state,
    };

    Ok(StepRun {
        exit_code,
        log,
        commands,
        command_failed,
    })
}
