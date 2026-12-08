//! Mapa de etiquetas de `runs-on` a imágenes de Docker (ADR 0002).

use std::collections::BTreeMap;
use std::fmt;

use thiserror::Error;

/// Imagen de `act` que imita al runner `ubuntu-24.04` de GitHub sin pesar 19 GB; es la base de
/// la de lcr.
pub const ACT_24_04_IMAGE: &str = "catthehacker/ubuntu:act-24.04";

/// Receta de la imagen de lcr para Ubuntu 24.04 (ADR 0002, opción B): `act-24.04` más Rust y las
/// librerías de Chromium que el runner de GitHub trae de serie.
pub const UBUNTU_24_04_DOCKERFILE: &str = include_str!("../images/ubuntu-24.04.Dockerfile");

/// Nombre de la imagen de lcr para Ubuntu 24.04. Lleva el hash de la receta: si la receta
/// cambia, la etiqueta también, y la imagen se vuelve a construir sola.
pub fn ubuntu_24_04_image() -> String {
    let hash = crate::docker_action::fnv1a(UBUNTU_24_04_DOCKERFILE.as_bytes()) & 0xffff_ffff_ffff;
    format!("lcr-local/ubuntu:24.04-{hash:012x}")
}

/// La receta de una imagen que lcr construye en vez de descargar; `None` para las demás.
pub fn builtin_dockerfile(image: &str) -> Option<&'static str> {
    (image == ubuntu_24_04_image()).then_some(UBUNTU_24_04_DOCKERFILE)
}
pub const UBUNTU_22_04_IMAGE: &str = "catthehacker/ubuntu:act-22.04";

#[derive(Debug, Error, PartialEq, Eq)]
pub enum ImageMapError {
    #[error("`{0}` is not LABEL=IMAGE")]
    MissingSeparator(String),
    #[error("empty label in `{0}`")]
    EmptyLabel(String),
    #[error("invalid image `{image}` for label `{label}`: it must be non-empty and have no spaces")]
    InvalidImage { label: String, image: String },
}

/// Por qué un job no puede correr aquí. Se enseña tal cual en el check como «no soportado».
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum UnsupportedRunner {
    NoLabels,
    MacOs { label: String },
    Windows { label: String },
    Arm { label: String },
    SelfHosted,
    UnknownLabel { label: String },
    MixedImages { labels: Vec<String> },
}

impl fmt::Display for UnsupportedRunner {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NoLabels => write!(f, "runs-on has no labels"),
            Self::MacOs { label } => {
                write!(
                    f,
                    "`{label}` needs a macOS runner, which only runs on Apple hardware"
                )
            }
            Self::Windows { label } => write!(
                f,
                "`{label}` needs a Windows runner, and Windows containers cannot run on Linux"
            ),
            Self::Arm { label } => write!(
                f,
                "`{label}` needs an ARM runner and this host is x86_64 (emulation would not match GitHub)"
            ),
            Self::SelfHosted => write!(
                f,
                "`self-hosted` names a specific machine, not an image lcr can provide"
            ),
            Self::UnknownLabel { label } => write!(
                f,
                "no image is configured for `{label}` (map one with --image {label}=IMAGE)"
            ),
            Self::MixedImages { labels } => write!(
                f,
                "labels {} map to different images, and no single runner has them all",
                labels
                    .iter()
                    .map(|label| format!("`{label}`"))
                    .collect::<Vec<_>>()
                    .join(", ")
            ),
        }
    }
}

/// Qué imagen hace de cada etiqueta. Las etiquetas se guardan en minúsculas porque GitHub las
/// compara sin distinguir mayúsculas.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ImageMap {
    images: BTreeMap<String, String>,
}

impl Default for ImageMap {
    fn default() -> Self {
        Self::github_hosted()
    }
}

impl ImageMap {
    /// Mapa vacío: ninguna etiqueta tiene imagen.
    pub fn empty() -> Self {
        Self {
            images: BTreeMap::new(),
        }
    }

    /// Las etiquetas de los runners alojados de GitHub que este PC puede imitar.
    pub fn github_hosted() -> Self {
        let mut images = BTreeMap::new();
        let ubuntu_24_04 = ubuntu_24_04_image();
        for (label, image) in [
            ("ubuntu-latest", ubuntu_24_04.as_str()),
            ("ubuntu-24.04", ubuntu_24_04.as_str()),
            ("ubuntu-22.04", UBUNTU_22_04_IMAGE),
        ] {
            images.insert(label.to_owned(), image.to_owned());
        }
        Self { images }
    }

    /// Apunta una etiqueta a una imagen, sustituyendo la que tuviera.
    pub fn set(&mut self, label: &str, image: &str) -> Result<(), ImageMapError> {
        let label = label.trim();
        let image = image.trim();
        if label.is_empty() {
            return Err(ImageMapError::EmptyLabel(format!("{label}={image}")));
        }
        if image.is_empty() || image.chars().any(char::is_whitespace) {
            return Err(ImageMapError::InvalidImage {
                label: label.to_owned(),
                image: image.to_owned(),
            });
        }
        self.images
            .insert(label.to_ascii_lowercase(), image.to_owned());
        Ok(())
    }

    /// Aplica una sustitución escrita como `ETIQUETA=IMAGEN`.
    pub fn apply_override(&mut self, spec: &str) -> Result<(), ImageMapError> {
        let (label, image) = spec
            .split_once('=')
            .ok_or_else(|| ImageMapError::MissingSeparator(spec.to_owned()))?;
        if label.trim().is_empty() {
            return Err(ImageMapError::EmptyLabel(spec.to_owned()));
        }
        self.set(label, image)
    }

    pub fn image_for(&self, label: &str) -> Option<&str> {
        self.images
            .get(&label.trim().to_ascii_lowercase())
            .map(String::as_str)
    }

    /// Elige la imagen de un job a partir de sus etiquetas ya resueltas (sin expresiones).
    pub fn resolve(&self, labels: &[String]) -> Result<&str, UnsupportedRunner> {
        let mut chosen: Option<&str> = None;
        for label in labels {
            let Some(image) = self.image_for(label) else {
                return Err(classify_unknown(label));
            };
            match chosen {
                Some(previous) if previous != image => {
                    return Err(UnsupportedRunner::MixedImages {
                        labels: labels.to_vec(),
                    });
                }
                _ => chosen = Some(image),
            }
        }
        chosen.ok_or(UnsupportedRunner::NoLabels)
    }
}

/// El motivo de una etiqueta sin imagen. Solo se mira cuando no hay imagen configurada, así que
/// quien apunte `macos-latest` a algo con `--image` lo usa bajo su responsabilidad.
fn classify_unknown(label: &str) -> UnsupportedRunner {
    let lower = label.trim().to_ascii_lowercase();
    let label = label.trim().to_owned();
    if lower == "self-hosted" {
        UnsupportedRunner::SelfHosted
    } else if lower.starts_with("macos") {
        UnsupportedRunner::MacOs { label }
    } else if lower.starts_with("windows") {
        UnsupportedRunner::Windows { label }
    } else if lower.ends_with("-arm") || lower.ends_with("-arm64") || lower == "arm64" {
        UnsupportedRunner::Arm { label }
    } else {
        UnsupportedRunner::UnknownLabel { label }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn labels(items: &[&str]) -> Vec<String> {
        items.iter().map(|item| (*item).to_owned()).collect()
    }

    #[test]
    fn ubuntu_labels_map_to_the_default_images() {
        let map = ImageMap::github_hosted();
        assert_eq!(
            map.resolve(&labels(&["ubuntu-latest"])),
            Ok(ubuntu_24_04_image().as_str())
        );
        assert_eq!(
            map.resolve(&labels(&["ubuntu-24.04"])),
            Ok(ubuntu_24_04_image().as_str())
        );
        assert_eq!(
            map.resolve(&labels(&["ubuntu-22.04"])),
            Ok(UBUNTU_22_04_IMAGE)
        );
    }

    #[test]
    fn the_lcr_image_is_built_from_its_recipe_and_named_by_it() {
        let image = ubuntu_24_04_image();
        assert!(image.starts_with("lcr-local/ubuntu:24.04-"), "{image}");
        assert_eq!(image, ubuntu_24_04_image());
        let recipe = builtin_dockerfile(&image).unwrap_or_default();
        assert!(recipe.contains(&format!("FROM {ACT_24_04_IMAGE}")));
        assert!(recipe.contains("rustup") && recipe.contains("libnspr4"));
        assert_eq!(builtin_dockerfile(ACT_24_04_IMAGE), None);
        assert_eq!(
            builtin_dockerfile("lcr-local/ubuntu:24.04-000000000000"),
            None
        );
    }

    #[test]
    fn labels_are_case_insensitive() {
        let map = ImageMap::github_hosted();
        assert_eq!(
            map.resolve(&labels(&["Ubuntu-Latest"])),
            Ok(ubuntu_24_04_image().as_str())
        );
    }

    #[test]
    fn labels_sharing_an_image_are_accepted() {
        let map = ImageMap::github_hosted();
        assert_eq!(
            map.resolve(&labels(&["ubuntu-latest", "ubuntu-24.04"])),
            Ok(ubuntu_24_04_image().as_str())
        );
    }

    #[test]
    fn labels_with_different_images_are_unsupported() {
        let map = ImageMap::github_hosted();
        assert_eq!(
            map.resolve(&labels(&["ubuntu-latest", "ubuntu-22.04"])),
            Err(UnsupportedRunner::MixedImages {
                labels: labels(&["ubuntu-latest", "ubuntu-22.04"])
            })
        );
    }

    #[test]
    fn hosts_lcr_cannot_imitate_are_unsupported_with_their_reason() {
        let map = ImageMap::github_hosted();
        let cases = [
            ("macos-latest", "macOS"),
            ("macos-14", "macOS"),
            ("windows-latest", "Windows"),
            ("ubuntu-24.04-arm", "ARM"),
            ("self-hosted", "self-hosted"),
            ("ubuntu-20.04", "no image is configured"),
        ];
        for (label, expected) in cases {
            let reason = match map.resolve(&labels(&[label])) {
                Err(reason) => reason.to_string(),
                Ok(image) => panic!("{label} resolved to {image}"),
            };
            assert!(reason.contains(expected), "{label}: {reason}");
        }
    }

    #[test]
    fn self_hosted_with_ubuntu_is_still_unsupported() {
        let map = ImageMap::github_hosted();
        assert_eq!(
            map.resolve(&labels(&["self-hosted", "ubuntu-latest"])),
            Err(UnsupportedRunner::SelfHosted)
        );
    }

    #[test]
    fn empty_runs_on_is_unsupported() {
        assert_eq!(
            ImageMap::github_hosted().resolve(&[]),
            Err(UnsupportedRunner::NoLabels)
        );
    }

    #[test]
    fn overrides_replace_and_add_labels() {
        let mut map = ImageMap::github_hosted();
        map.apply_override("ubuntu-latest=ghcr.io/me/runner@sha256:abc")
            .unwrap();
        map.apply_override(" Ubuntu-20.04 = ubuntu:20.04 ").unwrap();
        assert_eq!(
            map.resolve(&labels(&["ubuntu-latest"])),
            Ok("ghcr.io/me/runner@sha256:abc")
        );
        assert_eq!(map.image_for("ubuntu-20.04"), Some("ubuntu:20.04"));
    }

    #[test]
    fn malformed_overrides_are_errors() {
        let mut map = ImageMap::empty();
        assert_eq!(
            map.apply_override("ubuntu-latest"),
            Err(ImageMapError::MissingSeparator("ubuntu-latest".to_owned()))
        );
        assert_eq!(
            map.apply_override("=ubuntu:24.04"),
            Err(ImageMapError::EmptyLabel("=ubuntu:24.04".to_owned()))
        );
        assert!(matches!(
            map.apply_override("ubuntu-latest=my image"),
            Err(ImageMapError::InvalidImage { .. })
        ));
        assert!(matches!(
            map.apply_override("ubuntu-latest="),
            Err(ImageMapError::InvalidImage { .. })
        ));
    }

    #[test]
    fn empty_map_knows_nothing() {
        assert_eq!(
            ImageMap::empty().resolve(&labels(&["ubuntu-latest"])),
            Err(UnsupportedRunner::UnknownLabel {
                label: "ubuntu-latest".to_owned()
            })
        );
    }
}
