//! Checkpoints Git no intrusivos: capturan el working tree completo (incluidos archivos nuevos
//! no rastreados) en un commit huérfano bajo `refs/oai/checkpoints/*`, sin tocar el índice,
//! la rama ni el stash del usuario. `rollback` restaura el workspace a un checkpoint.

use crate::tools::proc;
use std::path::Path;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

const GIT_TIMEOUT: Duration = Duration::from_secs(60);
const REF_PREFIX: &str = "refs/oai/checkpoints";
const KEEP_CHECKPOINTS: usize = 30;
/// `.harness/` (sesión, trazas, logs) nunca se captura ni se revierte.
const EXCLUDE: &str = ":(exclude).harness";

#[derive(Debug, Clone)]
pub struct Checkpoint {
    pub commit: String,
    pub ref_name: String,
}

async fn git(workspace: &Path, args: &[&str], envs: &[(&str, &str)]) -> Option<String> {
    let mut c = tokio::process::Command::new("git");
    // Fidelidad byte a byte: sin conversión CRLF/LF (core.autocrlf=true es común en Windows)
    c.args(["-c", "core.autocrlf=false", "-c", "core.safecrlf=false", "-c", "core.quotePath=false"])
        .args(args)
        .current_dir(workspace);
    for (k, v) in envs {
        c.env(k, v);
    }
    // Identidad fija para commit-tree (funciona aunque el usuario no tenga user.name configurado)
    c.env("GIT_AUTHOR_NAME", "opened-ai")
        .env("GIT_AUTHOR_EMAIL", "oai@localhost")
        .env("GIT_COMMITTER_NAME", "opened-ai")
        .env("GIT_COMMITTER_EMAIL", "oai@localhost");
    let out = proc::run(c, GIT_TIMEOUT, 512 * 1024).await.ok()?;
    if out.code == Some(0) {
        Some(out.stdout.trim().to_string())
    } else {
        None
    }
}

/// Crea un commit con el estado actual del workspace (índice temporal; el índice real no se toca).
async fn snapshot_commit(workspace: &Path, label: &str) -> Option<String> {
    git(workspace, &["rev-parse", "--show-toplevel"], &[]).await?;
    let idx_rel = git(
        workspace,
        &["rev-parse", "--git-path", &format!("oai-index-{}", std::process::id())],
        &[],
    )
    .await?;
    let idx_path = if Path::new(&idx_rel).is_absolute() {
        std::path::PathBuf::from(&idx_rel)
    } else {
        workspace.join(&idx_rel)
    };
    let idx = idx_path.to_string_lossy().to_string();
    let env = [("GIT_INDEX_FILE", idx.as_str())];

    let head = git(workspace, &["rev-parse", "--verify", "-q", "HEAD"], &[]).await;
    let ok = match &head {
        Some(_) => git(workspace, &["read-tree", "HEAD"], &env).await.is_some(),
        None => git(workspace, &["read-tree", "--empty"], &env).await.is_some(),
    };
    let result = async {
        if !ok {
            return None;
        }
        let mut add = vec!["add", "-A", "--", "."];
        // `git add` termina con error si se excluye una ruta que .gitignore ya ignora
        if git(workspace, &["check-ignore", "-q", ".harness"], &[]).await.is_none() {
            add.push(EXCLUDE);
        }
        git(workspace, &add, &env).await?;
        let tree = git(workspace, &["write-tree"], &env).await?;
        let mut args = vec!["commit-tree", tree.as_str(), "-m", label];
        if let Some(h) = &head {
            args.push("-p");
            args.push(h.as_str());
        }
        git(workspace, &args, &[]).await
    }
    .await;
    let _ = std::fs::remove_file(&idx_path);
    result
}

/// Crea un checkpoint persistente. `None` si no es un repo Git.
pub async fn create_git_checkpoint(workspace: &Path, label: &str) -> Option<Checkpoint> {
    let commit = snapshot_commit(workspace, label).await?;
    let ts = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis())
        .unwrap_or(0);
    let slug: String = label
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() || c == '-' || c == '_' { c } else { '-' })
        .take(40)
        .collect();
    let ref_name = format!("{}/{}-{}", REF_PREFIX, ts, slug);
    git(workspace, &["update-ref", &ref_name, &commit], &[]).await?;
    prune_old(workspace).await;
    Some(Checkpoint { commit, ref_name })
}

/// Archivos que existían en el checkpoint y ahora tienen otro contenido o ya no están.
/// Los nuevos no cuentan, ni los lockfiles que reescriben las herramientas de compilación.
pub async fn files_altered_since(workspace: &Path, ck: &Checkpoint) -> Vec<String> {
    let Some(now) = snapshot_commit(workspace, "post").await else {
        return Vec::new();
    };
    let args = ["-c", "core.quotepath=off", "diff", "--relative", "--no-renames", "--name-only", "--diff-filter=MDT", ck.commit.as_str(), now.as_str()];
    git(workspace, &args, &[])
        .await
        .unwrap_or_default()
        .lines()
        .filter(|f| !f.ends_with(".lock") && !f.ends_with("package-lock.json"))
        .map(str::to_string)
        .collect()
}

async fn prune_old(workspace: &Path) {
    let Some(list) = git(
        workspace,
        &["for-each-ref", "--sort=-refname", "--format=%(refname)", REF_PREFIX],
        &[],
    )
    .await
    else {
        return;
    };
    for r in list.lines().skip(KEEP_CHECKPOINTS) {
        let _ = git(workspace, &["update-ref", "-d", r], &[]).await;
    }
}

/// Lista checkpoints (más reciente primero): `(ref, commit_corto, etiqueta)`.
pub async fn list_checkpoints(workspace: &Path) -> Vec<(String, String, String)> {
    git(
        workspace,
        &[
            "for-each-ref",
            "--sort=-refname",
            "--format=%(refname)|%(objectname:short)|%(contents:subject)",
            REF_PREFIX,
        ],
        &[],
    )
    .await
    .map(|s| {
        s.lines()
            .filter_map(|l| {
                let mut p = l.splitn(3, '|');
                Some((p.next()?.to_string(), p.next()?.to_string(), p.next().unwrap_or("").to_string()))
            })
            .collect()
    })
    .unwrap_or_default()
}

/// Restaura el workspace al checkpoint `target` (ref, hash o `None` = el más reciente):
/// archivos creados después se eliminan, modificados/borrados se recuperan. No toca el índice.
pub async fn rollback(workspace: &Path, target: Option<&str>) -> String {
    let target_commit = match target.map(str::trim).filter(|t| !t.is_empty()) {
        Some(t) => match git(workspace, &["rev-parse", "--verify", "-q", &format!("{}^{{commit}}", t)], &[]).await {
            Some(c) => c,
            None => return format!("[ERROR rollback]: checkpoint `{}` no existe.", t),
        },
        None => match list_checkpoints(workspace).await.first() {
            Some((r, _, _)) => match git(workspace, &["rev-parse", r], &[]).await {
                Some(c) => c,
                None => return "[ERROR rollback]: no se pudo resolver el último checkpoint.".into(),
            },
            None => return "[INFO rollback]: no hay checkpoints en este repositorio.".into(),
        },
    };

    // Estado actual (incluye no rastreados) para calcular qué cambió desde el checkpoint
    let Some(current) = snapshot_commit(workspace, "oai-rollback-probe").await else {
        return "[ERROR rollback]: no es un repositorio Git o no se pudo capturar el estado actual.".into();
    };
    let Some(diff) = git(
        workspace,
        &["diff", "--name-status", "--no-renames", "--relative", &target_commit, &current, "--", ".", EXCLUDE],
        &[],
    )
    .await
    else {
        return "[ERROR rollback]: `git diff` falló.".into();
    };

    let mut removed = 0usize;
    let mut not_removed: Vec<String> = Vec::new();
    let mut restore: Vec<String> = Vec::new();
    for line in diff.lines() {
        let mut parts = line.splitn(2, '\t');
        let (Some(status), Some(path)) = (parts.next(), parts.next()) else {
            continue;
        };
        if status.starts_with('A') {
            match std::fs::remove_file(workspace.join(path)) {
                Ok(_) => removed += 1,
                Err(e) => not_removed.push(format!("{} ({})", path, e)),
            }
        } else {
            restore.push(path.to_string());
        }
    }
    for chunk in restore.chunks(100) {
        let mut args: Vec<&str> = vec!["restore", "--source", &target_commit, "--worktree", "--"];
        args.extend(chunk.iter().map(|s| s.as_str()));
        if git(workspace, &args, &[]).await.is_none() {
            return format!(
                "[ERROR rollback]: `git restore` falló (¿git < 2.23?). {} archivos pendientes.",
                restore.len()
            );
        }
    }
    if !not_removed.is_empty() {
        return format!(
            "[ERROR rollback]: restaurado solo en parte; no se pudieron eliminar {} archivos: {}",
            not_removed.len(),
            not_removed.iter().take(10).cloned().collect::<Vec<_>>().join(", ")
        );
    }
    format!(
        "[OK] Workspace restaurado a {} ({} archivos recuperados, {} archivos nuevos eliminados).",
        &target_commit[..target_commit.len().min(10)],
        restore.len(),
        removed
    )
}

/// Resumen compacto (`git status -s` + `git diff --stat`) acotado al workspace.
pub async fn get_git_diff_summary(workspace: &Path) -> String {
    let stat = git(workspace, &["diff", "--stat", "--", "."], &[]).await.unwrap_or_default();
    let Some(status) = git(workspace, &["status", "--short", "--untracked-files=all", "--", "."], &[]).await else {
        return "Desconocidos: no es un repositorio Git o `git status` falló.".to_string();
    };
    let status: String = status.lines().take(40).collect::<Vec<_>>().join("\n");

    if stat.is_empty() && status.is_empty() {
        "Sin cambios en archivos rastreados por Git.".to_string()
    } else if stat.is_empty() {
        status
    } else {
        let stat_tail: String = stat.lines().rev().take(25).collect::<Vec<_>>().into_iter().rev().collect::<Vec<_>>().join("\n");
        format!("{}\n{}", status, stat_tail)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::process::Command;

    fn init_repo(tag: &str) -> std::path::PathBuf {
        let base = std::env::temp_dir().join(format!(
            "oai_ckpt_{}_{}_{}",
            tag,
            std::process::id(),
            SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default().as_nanos()
        ));
        fs::create_dir_all(&base).unwrap();
        let run = |args: &[&str]| {
            let out = Command::new("git").args(args).current_dir(&base).output().unwrap();
            assert!(out.status.success(), "git {:?}: {}", args, String::from_utf8_lossy(&out.stderr));
        };
        run(&["init", "-q"]);
        run(&["config", "user.email", "t@e.com"]);
        run(&["config", "user.name", "T"]);
        fs::write(base.join("a.txt"), "v1\n").unwrap();
        run(&["add", "."]);
        run(&["commit", "-q", "-m", "init"]);
        base
    }

    #[tokio::test]
    async fn checkpoint_captures_untracked_and_rollback_restores() {
        let ws = init_repo("rb");
        fs::write(ws.join("a.txt"), "v2-dirty\n").unwrap();
        fs::write(ws.join("keep_new.txt"), "creado antes del checkpoint\n").unwrap();
        let ck = create_git_checkpoint(&ws, "pre-subagent").await.expect("checkpoint");
        assert!(ck.ref_name.starts_with(REF_PREFIX));

        // El "subagente" rompe cosas
        fs::write(ws.join("a.txt"), "ROTO\n").unwrap();
        fs::remove_file(ws.join("keep_new.txt")).unwrap();
        fs::write(ws.join("basura.txt"), "x").unwrap();

        let msg = rollback(&ws, None).await;
        assert!(msg.starts_with("[OK]"), "{}", msg);
        assert_eq!(fs::read_to_string(ws.join("a.txt")).unwrap(), "v2-dirty\n");
        assert!(ws.join("keep_new.txt").exists());
        assert!(!ws.join("basura.txt").exists());

        // El índice real del usuario no se tocó
        let st = Command::new("git").args(["diff", "--cached", "--name-only"]).current_dir(&ws).output().unwrap();
        assert!(String::from_utf8_lossy(&st.stdout).trim().is_empty());
        let _ = fs::remove_dir_all(&ws);
    }

    #[tokio::test]
    async fn altered_files_include_untracked_ones_but_not_new_or_lockfiles() {
        let ws = init_repo("alt");
        fs::write(ws.join("página.html"), "buena\n").unwrap();
        fs::write(ws.join("borrar.txt"), "x\n").unwrap();
        fs::write(ws.join("Cargo.lock"), "1\n").unwrap();
        let ck = create_git_checkpoint(&ws, "c").await.unwrap();
        assert!(files_altered_since(&ws, &ck).await.is_empty());
        fs::write(ws.join("página.html"), "otra\n").unwrap();
        fs::remove_file(ws.join("borrar.txt")).unwrap();
        fs::write(ws.join("Cargo.lock"), "2\n").unwrap();
        fs::write(ws.join("nuevo.txt"), "x\n").unwrap();
        assert_eq!(files_altered_since(&ws, &ck).await, ["borrar.txt", "página.html"]);
        let _ = fs::remove_dir_all(&ws);
    }

    #[tokio::test]
    async fn checkpoint_never_captures_harness_dir_ignored_or_not() {
        for ignored in [true, false] {
            let ws = init_repo("ign");
            if ignored {
                fs::write(ws.join(".gitignore"), "**/.harness/\n").unwrap();
            }
            fs::create_dir_all(ws.join(".harness")).unwrap();
            fs::write(ws.join(".harness/PLAN.md"), "plan\n").unwrap();
            fs::write(ws.join("nuevo.txt"), "x\n").unwrap();
            let ck = create_git_checkpoint(&ws, "c").await.unwrap_or_else(|| panic!("ignored={ignored}"));
            let ls = Command::new("git")
                .args(["ls-tree", "-r", "--name-only", &ck.commit])
                .current_dir(&ws)
                .output()
                .unwrap();
            let files = String::from_utf8_lossy(&ls.stdout).to_string();
            assert!(files.contains("nuevo.txt") && !files.contains(".harness"), "{}", files);
            let _ = fs::remove_dir_all(&ws);
        }
    }

    #[tokio::test]
    async fn git_diff_summary_scopes_to_workspace_subdirectory() {
        let base = init_repo("scope");
        let sub = base.join("sub");
        fs::create_dir_all(&sub).unwrap();
        fs::write(base.join("a.txt"), "modified parent\n").unwrap();
        assert_eq!(get_git_diff_summary(&sub).await, "Sin cambios en archivos rastreados por Git.");
        fs::write(sub.join("child.txt"), "nuevo\n").unwrap();
        let s = get_git_diff_summary(&sub).await;
        assert!(s.contains("child.txt") && !s.contains("a.txt"), "{}", s);
        let _ = fs::remove_dir_all(&base);
    }
}
