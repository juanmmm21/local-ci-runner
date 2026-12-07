//! Lo puro de las acciones de Docker (`runs.using: docker` y `uses: docker://`): de qué imagen
//! sale el contenedor del paso, con qué `entrypoint` y argumentos, y cómo se parten los `args`
//! escritos como una sola cadena.
//!
//! El paso no corre dentro del contenedor del job sino en uno hermano (ADR 0006), que ve las
//! mismas carpetas compartidas: workspace, `RUNNER_TEMP`, evento y `HOME` de las acciones.

use std::path::{Component, Path, PathBuf};

/// `HOME` de los contenedores de las acciones de Docker, compartido por todas las del job (el
/// mismo sitio que en GitHub).
pub const ACTION_HOME_DIR: &str = "/github/home";

/// Repositorio local de las imágenes construidas desde el `Dockerfile` de una acción.
pub const BUILT_IMAGE_REPOSITORY: &str = "lcr-action";

/// Un paso que corre en su propio contenedor.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DockerRun {
    pub image: DockerStepImage,
    /// Sustituye al `ENTRYPOINT` de la imagen; `None` deja el suyo.
    pub entrypoint: Option<String>,
    /// Sustituyen al `CMD` de la imagen; vacíos dejan el suyo.
    pub args: Vec<String>,
}

/// De dónde sale la imagen del paso.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DockerStepImage {
    /// Imagen de un registro (`alpine:3`, `ghcr.io/owner/image@sha256:…`).
    Registry(String),
    /// Imagen construida desde el `Dockerfile` de la acción.
    Build {
        /// Contexto de la construcción en el host: la carpeta del `Dockerfile`, como en GitHub.
        context: PathBuf,
        /// Nombre del `Dockerfile` dentro del contexto.
        dockerfile: String,
        tag: String,
        /// Si una imagen ya construida con esa etiqueta vale: sí en las remotas, cuyo código
        /// es el de un commit; no en las locales, que pueden haber cambiado.
        reuse: bool,
    },
}

impl DockerStepImage {
    /// La imagen con la que se crea el contenedor.
    pub fn reference(&self) -> &str {
        match self {
            DockerStepImage::Registry(image) => image,
            DockerStepImage::Build { tag, .. } => tag,
        }
    }
}

/// Por qué no se puede construir la imagen de una acción.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DockerfileOutside(pub String);

/// La imagen que construye una acción cuyo `runs.image` es `dockerfile` (relativo a `action_dir`,
/// su carpeta en el host). La etiqueta sale de la carpeta y del `Dockerfile`, así que cada commit
/// de una acción remota tiene la suya.
pub fn build_image(
    action_dir: &Path,
    dockerfile: &str,
    remote: bool,
) -> Result<DockerStepImage, DockerfileOutside> {
    let relative = Path::new(dockerfile.trim_start_matches("./"));
    let inside = relative
        .components()
        .all(|part| matches!(part, Component::Normal(_)));
    let Some(file_name) = relative.file_name().filter(|_| inside) else {
        return Err(DockerfileOutside(dockerfile.to_owned()));
    };
    let full = action_dir.join(relative);
    let context = full
        .parent()
        .map_or_else(|| action_dir.to_path_buf(), Path::to_path_buf);
    let key = format!("{}\0{}", action_dir.display(), relative.display());
    let kind = if remote { "remote" } else { "local" };
    Ok(DockerStepImage::Build {
        context,
        dockerfile: file_name.to_string_lossy().into_owned(),
        tag: format!(
            "{BUILT_IMAGE_REPOSITORY}:{kind}-{:016x}",
            fnv1a(key.as_bytes())
        ),
        reuse: remote,
    })
}

/// FNV-1a de 64 bits: estable entre versiones de Rust, al contrario que `DefaultHasher`, y la
/// etiqueta de una imagen ya construida tiene que salir igual mañana.
pub(crate) fn fnv1a(bytes: &[u8]) -> u64 {
    bytes.iter().fold(0xcbf2_9ce4_8422_2325, |hash, byte| {
        (hash ^ u64::from(*byte)).wrapping_mul(0x0000_0100_0000_01b3)
    })
}

/// Parte el `with.args` de un `uses: docker://…` en argumentos: los separa el espacio en blanco,
/// las comillas dobles agrupan (y se quitan) y `\"` dentro de ellas es una comilla literal. Es lo
/// que describe la documentación de GitHub: «un argumento con espacios va entre comillas
/// dobles».
pub fn split_args(text: &str) -> Vec<String> {
    let mut args = Vec::new();
    let mut current = String::new();
    let mut started = false;
    let mut quoted = false;
    let mut chars = text.chars().peekable();
    while let Some(c) = chars.next() {
        match c {
            '"' => {
                quoted = !quoted;
                started = true;
            }
            '\\' if quoted && chars.peek() == Some(&'"') => {
                current.push('"');
                chars.next();
            }
            c if c.is_whitespace() && !quoted => {
                if started {
                    args.push(std::mem::take(&mut current));
                    started = false;
                }
            }
            c => {
                current.push(c);
                started = true;
            }
        }
    }
    if started {
        args.push(current);
    }
    args
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn args_split_on_whitespace_and_group_with_double_quotes() {
        assert_eq!(split_args("  a  b\tc "), ["a", "b", "c"]);
        assert_eq!(
            split_args(r#"echo "hello world" x"#),
            ["echo", "hello world", "x"]
        );
        assert_eq!(split_args(r#""say \"hi\"" ''"#), [r#"say "hi""#, "''"]);
        assert_eq!(split_args(r#"a "" b"#), ["a", "", "b"]);
        assert_eq!(split_args(r#"pre"fix suf"fix"#), ["prefix suffix"]);
        assert!(split_args("   ").is_empty());
    }

    #[test]
    fn built_images_use_the_dockerfile_folder_as_context() {
        let dir = Path::new("/cache/repos/o/r/abc");
        let image = build_image(dir, "docker/Dockerfile.ci", true).unwrap();
        let DockerStepImage::Build {
            context,
            dockerfile,
            tag,
            reuse,
        } = &image
        else {
            panic!("expected a build");
        };
        assert_eq!(context, Path::new("/cache/repos/o/r/abc/docker"));
        assert_eq!(dockerfile, "Dockerfile.ci");
        assert!(tag.starts_with("lcr-action:remote-"));
        assert!(reuse);
        assert_eq!(image.reference(), tag);

        let same = build_image(dir, "./docker/Dockerfile.ci", true).unwrap();
        assert_eq!(same, image);
        let other = build_image(dir, "Dockerfile", true).unwrap();
        assert_ne!(other.reference(), image.reference());
        let local = build_image(dir, "Dockerfile", false).unwrap();
        assert!(local.reference().starts_with("lcr-action:local-"));
    }

    #[test]
    fn dockerfiles_outside_the_action_are_rejected() {
        let dir = Path::new("/w");
        for bad in [
            "../Dockerfile",
            "/etc/Dockerfile",
            "a/../../Dockerfile",
            "",
            ".",
        ] {
            assert_eq!(
                build_image(dir, bad, false),
                Err(DockerfileOutside(bad.to_owned())),
                "{bad}"
            );
        }
    }
}
