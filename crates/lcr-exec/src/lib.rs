//! Ejecución de jobs de `local-ci-runner` en contenedores Docker desechables.
//!
//! De momento traduce las etiquetas de `runs-on` a imágenes (ADR 0002); el ciclo de vida de los
//! contenedores llega en el siguiente incremento.

pub mod image;

pub use image::{ImageMap, ImageMapError, UnsupportedRunner};
