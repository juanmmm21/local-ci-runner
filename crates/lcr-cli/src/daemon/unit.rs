//! `lcr daemon install`: escribe la unidad de systemd de usuario que deja el demonio corriendo en
//! segundo plano. Solo escribe el fichero; activarla (`systemctl --user enable --now`) es cosa de
//! quien la instala, porque desde ese momento el demonio publica checks en sus repos.

use std::path::{Component, Path, PathBuf};

use super::config::DaemonConfig;

/// Nombre de la unidad: `systemctl --user status lcr`.
pub const UNIT_NAME: &str = "lcr.service";

/// Segundos que systemd espera a que el demonio cierre tras SIGTERM antes de matarlo. Los jobs
/// cancelados aún corren sus pasos con `always()`; si no les da tiempo, los contenedores que
/// queden los borra `remove_orphans` en el siguiente arranque.
const STOP_TIMEOUT_SECS: u32 = 120;

/// Espera antes de volver a arrancar tras un fallo (Docker o la red aún no listos al iniciar
/// sesión, por ejemplo).
const RESTART_SECS: u32 = 30;

pub struct InstallArgs {
    pub config: PathBuf,
    /// Carpeta de las unidades de usuario; por defecto, la de systemd.
    pub unit_dir: Option<PathBuf>,
    pub force: bool,
}

/// El texto de la unidad para un binario y una configuración, ambos con ruta absoluta.
pub fn render_unit(exe: &Path, config: &Path) -> Result<String, String> {
    let exe_arg = exec_arg(exe)?;
    let config_arg = exec_arg(config)?;
    // Sin `After=docker.service` ni `network-online.target`: son unidades del sistema y el
    // gestor de usuario no las ve. Si Docker aún no responde, el demonio falla y `Restart` lo
    // vuelve a intentar.
    Ok(format!(
        "[Unit]
Description=local-ci-runner daemon: GitHub Actions jobs in local containers
Documentation=https://github.com/juanmmm21/local-ci-runner

[Service]
Type=exec
ExecStart={exe_arg} daemon --config {config_arg}
Restart=on-failure
RestartSec={RESTART_SECS}
# SIGTERM only to lcr, which cancels its jobs and closes its checks; whatever is left after
# TimeoutStopSec is killed.
KillMode=mixed
TimeoutStopSec={STOP_TIMEOUT_SECS}

[Install]
WantedBy=default.target
"
    ))
}

/// Un argumento de `ExecStart` entre comillas. systemd entiende las comillas dobles con escapes
/// de C, pero además sustituye `%x` (especificadores) y `$VAR` incluso dentro de ellas: se doblan.
fn exec_arg(path: &Path) -> Result<String, String> {
    if !path.is_absolute() {
        return Err(format!(
            "{}: systemd needs an absolute path",
            path.display()
        ));
    }
    let text = path
        .to_str()
        .ok_or_else(|| format!("{}: the path is not valid UTF-8", path.display()))?;
    let mut quoted = String::with_capacity(text.len() + 2);
    quoted.push('"');
    for character in text.chars() {
        match character {
            '\\' => quoted.push_str("\\\\"),
            '"' => quoted.push_str("\\\""),
            '%' => quoted.push_str("%%"),
            '$' => quoted.push_str("$$"),
            '\n' | '\r' => {
                return Err(format!(
                    "{}: a line break cannot go into a unit file",
                    path.display()
                ));
            }
            other => quoted.push(other),
        }
    }
    quoted.push('"');
    Ok(quoted)
}

/// `$XDG_CONFIG_HOME/systemd/user` o `~/.config/systemd/user`.
pub fn default_unit_dir() -> PathBuf {
    crate::github::config_home().join("systemd").join("user")
}

/// Un binario dentro de `target/` de cargo desaparece con `cargo clean` o cambia con cada
/// compilación: la unidad debe apuntar a uno instalado.
fn is_build_output(exe: &Path) -> bool {
    exe.components()
        .any(|part| part == Component::Normal("target".as_ref()))
}

pub fn install(args: &InstallArgs) -> Result<(), String> {
    let config = std::path::absolute(&args.config)
        .map_err(|problem| format!("{}: {problem}", args.config.display()))?;
    // Instalar una unidad que no arranca solo se descubriría en el journal: mejor ahora.
    let loaded = DaemonConfig::load(&config, crate::github::default_key_path())?;
    let exe = std::env::current_exe()
        .and_then(std::fs::canonicalize)
        .map_err(|problem| format!("cannot find the lcr binary: {problem}"))?;
    let unit = render_unit(&exe, &config)?;

    let dir = args.unit_dir.clone().unwrap_or_else(default_unit_dir);
    let path = dir.join(UNIT_NAME);
    match std::fs::read_to_string(&path) {
        Ok(existing) if existing == unit => {
            println!("{} is already up to date", path.display());
            return print_next_steps(&exe, &loaded);
        }
        Ok(_) if !args.force => {
            return Err(format!(
                "{} already exists and is different: use --force to replace it",
                path.display()
            ));
        }
        Ok(_) => {}
        Err(problem) if problem.kind() == std::io::ErrorKind::NotFound => {}
        Err(problem) => return Err(format!("{}: {problem}", path.display())),
    }
    std::fs::create_dir_all(&dir).map_err(|problem| format!("{}: {problem}", dir.display()))?;
    std::fs::write(&path, &unit).map_err(|problem| format!("{}: {problem}", path.display()))?;
    println!("wrote {}", path.display());
    print_next_steps(&exe, &loaded)
}

fn print_next_steps(exe: &Path, config: &DaemonConfig) -> Result<(), String> {
    if is_build_output(exe) {
        println!(
            "warning: {} is a cargo build output; install lcr with `cargo install --path crates/lcr-cli --locked` and run this again from ~/.cargo/bin/lcr",
            exe.display()
        );
    }
    println!(
        "it runs `{}` on {}",
        exe.display(),
        crate::plural(config.repos.len(), "repository")
    );
    println!("next:");
    println!("  systemctl --user daemon-reload");
    println!("  systemctl --user enable --now {UNIT_NAME}");
    println!("  loginctl enable-linger \"$USER\"   # keep it running without an open session");
    println!("  journalctl --user -u {UNIT_NAME} -f");
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unit_runs_the_daemon_with_its_config() {
        let unit = render_unit(
            Path::new("/home/juan/.cargo/bin/lcr"),
            Path::new("/home/juan/.config/lcr/daemon.toml"),
        )
        .expect("unit");
        assert!(unit.contains(
            "ExecStart=\"/home/juan/.cargo/bin/lcr\" daemon --config \"/home/juan/.config/lcr/daemon.toml\"\n"
        ));
        assert!(unit.contains("KillMode=mixed\n"));
        assert!(unit.contains("TimeoutStopSec=120\n"));
        assert!(unit.contains("Restart=on-failure\n"));
        assert!(unit.contains("WantedBy=default.target\n"));
    }

    #[test]
    fn paths_are_escaped_for_systemd() {
        assert_eq!(
            exec_arg(Path::new("/a b/100%/$HOME/\"x\"\\y")).expect("quoted"),
            "\"/a b/100%%/$$HOME/\\\"x\\\"\\\\y\""
        );
        assert!(exec_arg(Path::new("relative/lcr")).is_err());
        assert!(exec_arg(Path::new("/bad\nname")).is_err());
    }

    #[test]
    fn cargo_build_outputs_are_spotted() {
        assert!(is_build_output(Path::new(
            "/home/juan/Desarrollo/local-ci-runner/target/release/lcr"
        )));
        assert!(!is_build_output(Path::new("/home/juan/.cargo/bin/lcr")));
        assert!(!is_build_output(Path::new("/opt/targets/lcr")));
    }

    /// Carpeta temporal propia de cada test, vacía al empezar.
    fn scratch(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("lcr-unit-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("scratch dir");
        dir
    }

    #[test]
    fn install_writes_once_and_refuses_to_overwrite_a_different_unit() {
        let dir = scratch("install");
        let config = dir.join("daemon.toml");
        std::fs::write(
            &config,
            "app-id = 1\napp-key = \"key.pem\"\n[[repo]]\nname = \"octo/hello\"\n",
        )
        .expect("config");
        let units = dir.join("units");
        let args = InstallArgs {
            config: config.clone(),
            unit_dir: Some(units.clone()),
            force: false,
        };
        install(&args).expect("first install");
        let written = std::fs::read_to_string(units.join(UNIT_NAME)).expect("unit");
        assert!(written.contains(&format!("--config \"{}\"", config.display())));
        install(&args).expect("same unit again");

        std::fs::write(units.join(UNIT_NAME), "[Unit]\n").expect("edit");
        assert!(install(&args).expect_err("different").contains("--force"));
        install(&InstallArgs {
            force: true,
            ..args
        })
        .expect("forced");
        assert_eq!(
            std::fs::read_to_string(units.join(UNIT_NAME)).expect("unit"),
            written
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn install_rejects_a_broken_config() {
        let dir = scratch("broken");
        let config = dir.join("daemon.toml");
        std::fs::write(&config, "app-id = 1\n").expect("config");
        let problem = install(&InstallArgs {
            config,
            unit_dir: Some(dir.join("units")),
            force: false,
        })
        .expect_err("no repos");
        assert!(!dir.join("units").exists(), "{problem}");
        let _ = std::fs::remove_dir_all(&dir);
    }
}
