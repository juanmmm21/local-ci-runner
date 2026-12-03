//! El checkout local sobre el que corre `lcr run`: qué commit y rama es, de qué repo de GitHub, y
//! una copia desechable para cada job.
//!
//! La copia es un `git clone --local` del commit actual más los cambios sin commitear: lo mismo
//! que vería el job en GitHub si se hiciera push ahora, con `.git` incluido (los pasos que usan
//! `git describe` o `git log` funcionan), y sin tocar el checkout de verdad ni arrastrar lo
//! ignorado (`target/`, `node_modules/`).

use std::fs;
use std::io;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::process::Command;

/// Lo que se sabe del checkout.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Checkout {
    pub root: PathBuf,
    pub sha: String,
    /// `refs/heads/<rama>`, o `None` con el HEAD suelto.
    pub git_ref: Option<String>,
    /// `owner/repo` sacado del remoto `origin` si apunta a GitHub.
    pub repository: Option<String>,
    /// Rama por defecto según `origin/HEAD`, si el clon la conoce.
    pub default_branch: Option<String>,
}

fn git(dir: &Path, args: &[&str]) -> Result<Vec<u8>, String> {
    let output = Command::new("git")
        .arg("-C")
        .arg(dir)
        .args(args)
        .output()
        .map_err(|error| format!("cannot run git: {error}"))?;
    if output.status.success() {
        Ok(output.stdout)
    } else {
        Err(format!(
            "git {} failed: {}",
            args.join(" "),
            String::from_utf8_lossy(&output.stderr).trim()
        ))
    }
}

fn git_text(dir: &Path, args: &[&str]) -> Result<String, String> {
    git(dir, args).map(|bytes| String::from_utf8_lossy(&bytes).trim().to_owned())
}

/// Inspecciona el repo git que contiene `dir`.
pub fn inspect(dir: &Path) -> Result<Checkout, String> {
    let root = PathBuf::from(git_text(dir, &["rev-parse", "--show-toplevel"])?);
    let sha = git_text(&root, &["rev-parse", "HEAD"])?;
    let git_ref = git_text(&root, &["symbolic-ref", "-q", "HEAD"]).ok();
    let repository = git_text(&root, &["remote", "get-url", "origin"])
        .ok()
        .and_then(|url| github_repository(&url));
    let default_branch = git_text(
        &root,
        &["symbolic-ref", "-q", "--short", "refs/remotes/origin/HEAD"],
    )
    .ok()
    .and_then(|name| name.strip_prefix("origin/").map(str::to_owned))
    .filter(|name| !name.is_empty());
    Ok(Checkout {
        root,
        sha,
        git_ref,
        repository,
        default_branch,
    })
}

/// `owner/repo` de una URL de remoto de GitHub (https, ssh o `git@`).
pub fn github_repository(url: &str) -> Option<String> {
    let url = url.trim();
    let path = [
        "https://github.com/",
        "http://github.com/",
        "ssh://git@github.com/",
    ]
    .iter()
    .find_map(|prefix| url.strip_prefix(prefix))
    .or_else(|| url.strip_prefix("git@github.com:"))?;
    let path = path.trim_end_matches('/');
    let path = path.strip_suffix(".git").unwrap_or(path);
    let (owner, repo) = path.split_once('/')?;
    if owner.is_empty() || repo.is_empty() || repo.contains('/') {
        return None;
    }
    Some(format!("{owner}/{repo}"))
}

/// Copia el checkout en `dest` (que no debe existir): clon local del commit actual, en la misma
/// rama, más los ficheros cambiados, nuevos o borrados respecto a él.
pub fn copy_checkout(checkout: &Checkout, dest: &Path) -> Result<(), String> {
    let parent = dest
        .parent()
        .ok_or_else(|| format!("{} has no parent directory", dest.display()))?;
    fs::create_dir_all(parent)
        .map_err(|error| format!("cannot create {}: {error}", parent.display()))?;
    let source = checkout.root.to_string_lossy();
    let target = dest.to_string_lossy();
    // Con enlaces duros el clon es casi gratis, pero no cruzan de un sistema de ficheros a otro
    // y git no cae solo a copiar.
    let same_device = match (fs::metadata(&checkout.root), fs::metadata(parent)) {
        (Ok(source), Ok(target)) => source.dev() == target.dev(),
        _ => false,
    };
    let links = if same_device {
        "--local"
    } else {
        "--no-hardlinks"
    };
    git(
        parent,
        &["clone", "--quiet", links, "--no-checkout", &source, &target],
    )?;
    match checkout
        .git_ref
        .as_deref()
        .and_then(|git_ref| git_ref.strip_prefix("refs/heads/"))
    {
        Some(branch) => git(dest, &["checkout", "--quiet", "-B", branch, &checkout.sha])?,
        None => git(dest, &["checkout", "--quiet", "--detach", &checkout.sha])?,
    };

    // Cambios respecto a HEAD (en el índice o no) y ficheros nuevos que git no ignora.
    let mut changed = split_nul(&git(
        &checkout.root,
        &["diff", "--name-only", "-z", "--no-renames", "HEAD"],
    )?);
    changed.extend(split_nul(&git(
        &checkout.root,
        &["ls-files", "-z", "--others", "--exclude-standard"],
    )?));
    for relative in changed {
        copy_entry(&checkout.root.join(&relative), &dest.join(&relative))
            .map_err(|error| format!("cannot copy {relative}: {error}"))?;
    }
    Ok(())
}

fn split_nul(bytes: &[u8]) -> Vec<String> {
    bytes
        .split(|byte| *byte == 0)
        .filter(|part| !part.is_empty())
        .map(|part| String::from_utf8_lossy(part).into_owned())
        .collect()
}

/// Lleva una ruta del checkout a la copia tal como está: fichero, enlace simbólico o borrada.
fn copy_entry(source: &Path, dest: &Path) -> io::Result<()> {
    let metadata = match fs::symlink_metadata(source) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            return match fs::remove_file(dest) {
                Err(error) if error.kind() != io::ErrorKind::NotFound => Err(error),
                _ => Ok(()),
            };
        }
        Err(error) => return Err(error),
    };
    if let Some(parent) = dest.parent() {
        fs::create_dir_all(parent)?;
    }
    if fs::symlink_metadata(dest).is_ok() {
        fs::remove_file(dest)?;
    }
    if metadata.file_type().is_symlink() {
        std::os::unix::fs::symlink(fs::read_link(source)?, dest)
    } else {
        // `fs::copy` conserva los permisos, el bit de ejecución incluido.
        fs::copy(source, dest).map(|_| ())
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::expect_used, clippy::unwrap_used)]
    use super::*;

    #[test]
    fn github_urls_give_owner_and_repo() {
        for url in [
            "https://github.com/juanmmm21/local-ci-runner.git",
            "https://github.com/juanmmm21/local-ci-runner",
            "git@github.com:juanmmm21/local-ci-runner.git",
            "ssh://git@github.com/juanmmm21/local-ci-runner/",
        ] {
            assert_eq!(
                github_repository(url).as_deref(),
                Some("juanmmm21/local-ci-runner"),
                "{url}"
            );
        }
        assert_eq!(github_repository("https://gitlab.com/a/b.git"), None);
        assert_eq!(github_repository("https://github.com/only-owner"), None);
    }

    fn run_git(dir: &Path, args: &[&str]) {
        git(dir, args).expect("git");
    }

    #[test]
    fn copy_has_head_plus_uncommitted_changes_and_not_ignored_files() {
        let base = std::env::temp_dir().join(format!("lcr-checkout-test-{}", std::process::id()));
        let _ = fs::remove_dir_all(&base);
        let repo = base.join("repo");
        fs::create_dir_all(repo.join("src")).expect("repo");
        run_git(&repo, &["init", "--quiet", "--initial-branch=work"]);
        run_git(&repo, &["config", "user.email", "test@example.com"]);
        run_git(&repo, &["config", "user.name", "test"]);
        fs::write(repo.join("committed.txt"), "v1").expect("write");
        fs::write(repo.join("deleted.txt"), "bye").expect("write");
        fs::write(repo.join(".gitignore"), "target/\n").expect("write");
        run_git(&repo, &["add", "."]);
        run_git(
            &repo,
            &[
                "-c",
                "commit.gpgsign=false",
                "commit",
                "--quiet",
                "-m",
                "first",
            ],
        );
        fs::write(repo.join("committed.txt"), "v2").expect("write");
        fs::write(repo.join("src/new.rs"), "fn main() {}").expect("write");
        fs::remove_file(repo.join("deleted.txt")).expect("remove");
        fs::create_dir_all(repo.join("target")).expect("target");
        fs::write(repo.join("target/big.bin"), "ignored").expect("write");
        fs::write(repo.join("staged.txt"), "staged").expect("write");
        run_git(&repo, &["add", "staged.txt"]);

        let checkout = inspect(&repo.join("src")).expect("inspect");
        assert_eq!(checkout.git_ref.as_deref(), Some("refs/heads/work"));
        assert_eq!(checkout.repository, None);
        let copy = base.join("copy");
        copy_checkout(&checkout, &copy).expect("copy");

        let read = |path: &str| fs::read_to_string(copy.join(path)).expect(path);
        assert_eq!(read("committed.txt"), "v2");
        assert_eq!(read("src/new.rs"), "fn main() {}");
        assert_eq!(read("staged.txt"), "staged");
        assert!(!copy.join("deleted.txt").exists());
        assert!(!copy.join("target").exists());
        assert_eq!(
            git_text(&copy, &["symbolic-ref", "HEAD"]).expect("branch"),
            "refs/heads/work"
        );
        assert_eq!(
            git_text(&copy, &["rev-parse", "HEAD"]).expect("sha"),
            checkout.sha
        );
        fs::remove_dir_all(&base).expect("cleanup");
    }
}
