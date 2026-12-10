//! Secretos de un repo para el contexto `secrets` de sus jobs (ADR 0026).
//!
//! Se leen de un fichero TOML de nivel superior (`NOMBRE = "valor"`) que solo puede leer su
//! dueño, como una clave de SSH. Nunca se guardan en el historial ni salen en el log: cada valor
//! va a la máscara del job. Quién los recibe lo decide quien llama (el demonio, por la confianza
//! del evento); aquí solo se leen y se validan con las reglas de nombres de GitHub.

use std::fmt;
use std::path::Path;

use indexmap::IndexMap;

/// Tope de GitHub para el valor de un secreto: 48 KB.
const MAX_SECRET_BYTES: usize = 48 * 1024;

/// Secretos con su nombre en mayúsculas, como los guarda GitHub. `Debug` no enseña los valores.
#[derive(Clone, Default, PartialEq, Eq)]
pub struct Secrets {
    values: IndexMap<String, String>,
}

impl fmt::Debug for Secrets {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.debug_set().entries(self.values.keys()).finish()
    }
}

impl Secrets {
    pub fn len(&self) -> usize {
        self.values.len()
    }

    pub fn is_empty(&self) -> bool {
        self.values.is_empty()
    }

    pub fn names(&self) -> impl Iterator<Item = &str> {
        self.values.keys().map(String::as_str)
    }

    /// Nombre → valor, para el contexto `secrets` del job.
    pub fn to_map(&self) -> IndexMap<String, String> {
        self.values.clone()
    }

    /// Lee el texto de un fichero de secretos. Los errores dicen el nombre, nunca el valor.
    pub fn parse(text: &str) -> Result<Self, String> {
        let table: toml::Table = toml::from_str(text).map_err(|problem| {
            // El mensaje de `toml` cita la línea, que puede ser un valor: solo se da la posición.
            match problem.span() {
                Some(span) => format!(
                    "not valid TOML near line {}",
                    text[..span.start.min(text.len())].lines().count().max(1)
                ),
                None => "not valid TOML".to_owned(),
            }
        })?;
        let mut values = IndexMap::new();
        for (name, value) in table {
            check_name(&name)?;
            let toml::Value::String(value) = value else {
                return Err(format!("`{name}` must be a string"));
            };
            if value.is_empty() {
                return Err(format!(
                    "`{name}` is empty: an empty secret can't be masked in the log"
                ));
            }
            if value.len() > MAX_SECRET_BYTES {
                return Err(format!("`{name}` is longer than 48 KB"));
            }
            let upper = name.to_ascii_uppercase();
            if values.contains_key(&upper) {
                return Err(format!(
                    "`{name}` is listed twice (secret names ignore case)"
                ));
            }
            values.insert(upper, value);
        }
        values.sort_keys();
        Ok(Self { values })
    }

    /// Lee un fichero de secretos. Se niega si el grupo u otros pueden leerlo o escribirlo.
    pub fn load(path: &Path) -> Result<Self, String> {
        let shown = path.display();
        let metadata = std::fs::metadata(path).map_err(|problem| format!("{shown}: {problem}"))?;
        check_mode(metadata_mode(&metadata)).map_err(|problem| format!("{shown}: {problem}"))?;
        let text =
            std::fs::read_to_string(path).map_err(|problem| format!("{shown}: {problem}"))?;
        Self::parse(&text).map_err(|problem| format!("{shown}: {problem}"))
    }
}

fn metadata_mode(metadata: &std::fs::Metadata) -> u32 {
    use std::os::unix::fs::PermissionsExt;
    metadata.permissions().mode()
}

/// Como `ssh` con las claves: si otro usuario del PC puede leerlo, ya no es secreto.
fn check_mode(mode: u32) -> Result<(), String> {
    if mode & 0o077 != 0 {
        return Err(format!(
            "other users can access it (mode {:o}); run `chmod 600` on it",
            mode & 0o777
        ));
    }
    Ok(())
}

/// Reglas de GitHub: letras, números y `_`, sin empezar por número ni por `GITHUB_`.
fn check_name(name: &str) -> Result<(), String> {
    let valid = name
        .bytes()
        .all(|byte| byte.is_ascii_alphanumeric() || byte == b'_')
        && name
            .bytes()
            .next()
            .is_some_and(|first| !first.is_ascii_digit());
    if !valid {
        return Err(format!(
            "`{name}` is not a valid secret name (letters, digits and `_`, not starting with a digit)"
        ));
    }
    if name.to_ascii_uppercase().starts_with("GITHUB_") {
        return Err(format!(
            "`{name}`: names starting with GITHUB_ are reserved (the job token is `secrets.GITHUB_TOKEN`)"
        ));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn secrets_are_read_with_upper_case_names_and_multiline_values() {
        let secrets = Secrets::parse(
            "cloudflare_api_token = \"abc\"\nDEPLOY_KEY = \"\"\"\n-----BEGIN-----\nxyz\n\"\"\"\n",
        )
        .expect("valid");
        assert_eq!(
            secrets.names().collect::<Vec<_>>(),
            ["CLOUDFLARE_API_TOKEN", "DEPLOY_KEY"]
        );
        let map = secrets.to_map();
        assert_eq!(map["CLOUDFLARE_API_TOKEN"], "abc");
        assert_eq!(map["DEPLOY_KEY"], "-----BEGIN-----\nxyz\n");
    }

    #[test]
    fn debug_never_shows_the_values() {
        let secrets = Secrets::parse("TOKEN = \"hunter2\"").expect("valid");
        let shown = format!("{secrets:?}");
        assert!(shown.contains("TOKEN"));
        assert!(!shown.contains("hunter2"));
    }

    #[test]
    fn bad_names_and_values_are_refused_without_quoting_the_value() {
        for (text, wanted) in [
            ("1TOKEN = \"x\"", "not a valid secret name"),
            ("\"MY-TOKEN\" = \"x\"", "not a valid secret name"),
            ("github_token = \"x\"", "reserved"),
            ("TOKEN = 3", "must be a string"),
            ("TOKEN = \"\"", "empty"),
            ("token = \"a\"\nTOKEN = \"b\"", "listed twice"),
            ("[group]\nTOKEN = \"x\"", "must be a string"),
        ] {
            let problem = Secrets::parse(text).expect_err(text);
            assert!(problem.contains(wanted), "{text}: {problem}");
        }
        let huge = format!("TOKEN = \"{}\"", "a".repeat(MAX_SECRET_BYTES + 1));
        assert!(Secrets::parse(&huge).expect_err("huge").contains("48 KB"));
        let broken = Secrets::parse("TOKEN = \"s3cr3t\nOTHER = 1").expect_err("broken");
        assert!(broken.contains("line"), "{broken}");
        assert!(!broken.contains("s3cr3t"), "{broken}");
    }

    #[test]
    fn only_files_private_to_their_owner_are_read() {
        assert!(check_mode(0o100600).is_ok());
        assert!(check_mode(0o100400).is_ok());
        assert!(
            check_mode(0o100640)
                .expect_err("group")
                .contains("chmod 600")
        );
        assert!(check_mode(0o100604).is_err());
    }

    #[test]
    fn load_checks_the_file_on_disk() {
        use std::os::unix::fs::PermissionsExt;
        let dir = std::env::temp_dir().join(format!("lcr-secrets-{}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("dir");
        let path = dir.join("repo.toml");
        std::fs::write(&path, "TOKEN = \"x\"\n").expect("write");
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644)).expect("chmod");
        assert!(Secrets::load(&path).is_err());
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).expect("chmod");
        assert_eq!(Secrets::load(&path).expect("private").len(), 1);
        std::fs::remove_dir_all(&dir).expect("cleanup");
    }
}
