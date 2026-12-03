//! `hashFiles(...)` sobre el workspace del job, que está en el disco del PC (montado en el
//! contenedor): se lee directamente, sin pasar por Docker.
//!
//! Como el runner oficial: los patrones son globs relativos a `GITHUB_WORKSPACE` (también se
//! aceptan con la ruta absoluta del contenedor), uno por línea, `!` excluye y el último que casa
//! manda; un patrón que casa con una carpeta incluye todo lo de dentro; solo cuentan ficheros
//! dentro del workspace. El resultado es el SHA-256 de la concatenación de los SHA-256 de cada
//! fichero, o vacío si no casa ninguno. Los ficheros se recorren en orden de ruta, así que el
//! valor es estable entre ejecuciones de `lcr` aunque no sea el mismo número que da GitHub.

use std::fs;
use std::io;
use std::path::{Path, PathBuf};

use globset::{GlobBuilder, GlobMatcher};
use sha2::{Digest, Sha256};

use crate::container::WORKSPACE_DIR;

struct Pattern {
    exclude: bool,
    matcher: GlobMatcher,
}

pub fn hash_files(workspace: &Path, patterns: &[String]) -> Result<String, String> {
    let patterns = compile(patterns)?;
    if patterns.is_empty() {
        return Ok(String::new());
    }
    let mut files = Vec::new();
    walk(workspace, workspace, &mut files)
        .map_err(|error| format!("cannot read the workspace: {error}"))?;
    files.sort();
    let mut total = Sha256::new();
    let mut matched = 0usize;
    for (relative, path) in &files {
        if !included(&patterns, relative) {
            continue;
        }
        let mut file =
            fs::File::open(path).map_err(|error| format!("cannot read `{relative}`: {error}"))?;
        let mut hasher = Sha256::new();
        io::copy(&mut file, &mut hasher)
            .map_err(|error| format!("cannot read `{relative}`: {error}"))?;
        total.update(hasher.finalize());
        matched += 1;
    }
    if matched == 0 {
        return Ok(String::new());
    }
    Ok(total
        .finalize()
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect())
}

fn compile(patterns: &[String]) -> Result<Vec<Pattern>, String> {
    let mut compiled = Vec::new();
    for line in patterns.iter().flat_map(|pattern| pattern.lines()) {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let (exclude, glob) = match line.strip_prefix('!') {
            Some(rest) => (true, rest.trim_start()),
            None => (false, line),
        };
        let glob = glob.strip_prefix("./").unwrap_or(glob);
        let glob = match glob.strip_prefix(WORKSPACE_DIR) {
            Some(rest) => rest.trim_start_matches('/'),
            // Una ruta absoluta fuera del workspace nunca casa con nada de dentro.
            None if glob.starts_with('/') => continue,
            None => glob,
        };
        let glob = glob.trim_end_matches('/');
        if glob.is_empty() {
            continue;
        }
        let matcher = GlobBuilder::new(glob)
            .literal_separator(true)
            .backslash_escape(true)
            .build()
            .map_err(|error| format!("invalid pattern `{line}`: {error}"))?
            .compile_matcher();
        compiled.push(Pattern { exclude, matcher });
    }
    Ok(compiled)
}

/// El fichero o alguna de sus carpetas casa con el último patrón que dice algo de él.
fn included(patterns: &[Pattern], relative: &str) -> bool {
    let mut candidates = vec![relative];
    let mut rest = relative;
    while let Some((parent, _)) = rest.rsplit_once('/') {
        candidates.push(parent);
        rest = parent;
    }
    let mut verdict = false;
    for pattern in patterns {
        if candidates
            .iter()
            .any(|candidate| pattern.matcher.is_match(candidate))
        {
            verdict = !pattern.exclude;
        }
    }
    verdict
}

/// Ficheros normales bajo `dir`, con su ruta relativa con `/`. No sigue enlaces a carpetas
/// (podrían salir del workspace o dar vueltas); un enlace a fichero cuenta si apunta dentro.
fn walk(root: &Path, dir: &Path, files: &mut Vec<(String, PathBuf)>) -> io::Result<()> {
    for item in fs::read_dir(dir)? {
        let item = item?;
        let path = item.path();
        let kind = item.file_type()?;
        if kind.is_dir() {
            walk(root, &path, files)?;
            continue;
        }
        if kind.is_symlink() {
            let inside = fs::canonicalize(&path)
                .ok()
                .zip(fs::canonicalize(root).ok())
                .is_some_and(|(target, root)| target.starts_with(root) && target.is_file());
            if !inside {
                continue;
            }
        } else if !kind.is_file() {
            continue;
        }
        if let Ok(relative) = path.strip_prefix(root) {
            let relative = relative.to_string_lossy().replace('\\', "/");
            files.push((relative, path));
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn workspace(name: &str) -> PathBuf {
        let dir =
            std::env::temp_dir().join(format!("lcr-hash-files-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        for (file, content) in [
            ("Cargo.lock", "root"),
            ("crates/a/Cargo.lock", "a"),
            ("crates/b/Cargo.lock", "b"),
            ("crates/b/src/lib.rs", "lib"),
            ("vendor/x/Cargo.lock", "vendored"),
        ] {
            let path = dir.join(file);
            fs::create_dir_all(path.parent().expect("parent")).expect("dir");
            fs::write(path, content).expect("write");
        }
        dir
    }

    fn patterns(patterns: &[&str]) -> Vec<String> {
        patterns
            .iter()
            .map(|pattern| (*pattern).to_owned())
            .collect()
    }

    fn expected(contents: &[&str]) -> String {
        let mut total = Sha256::new();
        for content in contents {
            total.update(Sha256::digest(content.as_bytes()));
        }
        total
            .finalize()
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect()
    }

    #[test]
    fn hashes_the_matching_files_in_path_order() {
        let dir = workspace("order");
        let hash = |p: &[&str]| hash_files(&dir, &patterns(p)).expect("hash");
        // `**/` también casa en la raíz.
        assert_eq!(
            hash(&["**/Cargo.lock"]),
            expected(&["root", "a", "b", "vendored"])
        );
        assert_eq!(hash(&["Cargo.lock"]), expected(&["root"]));
        assert_eq!(
            hash(&["/github/workspace/crates/*/Cargo.lock"]),
            expected(&["a", "b"])
        );
        // El último patrón que casa manda, y una carpeta lleva todo lo de dentro.
        assert_eq!(
            hash(&["**/Cargo.lock\n!vendor", "crates/b"]),
            expected(&["root", "a", "b", "lib"])
        );
        assert_eq!(hash(&["**/*.toml"]), "");
        assert_eq!(hash(&["/etc/passwd"]), "");
        assert!(hash_files(&dir, &patterns(&["[unclosed"])).is_err());
        fs::remove_dir_all(dir).expect("cleanup");
    }

    #[test]
    fn symlinks_never_leave_the_workspace() {
        let dir = workspace("links");
        std::os::unix::fs::symlink("/etc/hostname", dir.join("outside.lock")).expect("link");
        std::os::unix::fs::symlink(dir.join("Cargo.lock"), dir.join("inside.lock")).expect("link");
        std::os::unix::fs::symlink("/etc", dir.join("etc")).expect("link");
        assert_eq!(
            hash_files(&dir, &patterns(&["*.lock", "etc/**"])).expect("hash"),
            expected(&["root", "root"])
        );
        fs::remove_dir_all(dir).expect("cleanup");
    }
}
