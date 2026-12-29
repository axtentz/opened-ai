use crate::tools::fsutil;
use crate::tools::proc::kill_tree;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::fs::{self, File};
use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BgProcessRecord {
    pub name: String,
    pub pid: u32,
    pub command: String,
    pub log_file: String,
    /// Hora de inicio del proceso según el SO: distingue el nuestro de otro que recicle su PID.
    #[serde(default)]
    pub started: u64,
}

fn process_start(pid: u32) -> Option<u64> {
    let pid = sysinfo::Pid::from_u32(pid);
    let mut sys = sysinfo::System::new().ok()?;
    sys.refresh_processes(sysinfo::ProcessesToUpdate::Some(&[pid]), true);
    sys.process(pid).map(|p| p.start_time())
}

/// Mata el proceso registrado solo si sigue siendo el mismo.
fn kill_recorded(rec: &BgProcessRecord) -> bool {
    let same = rec.started != 0 && process_start(rec.pid) == Some(rec.started);
    if same {
        kill_tree(rec.pid);
    }
    same
}

fn registry_path(workspace: &Path) -> PathBuf {
    workspace.join(".harness").join("bg_procs.json")
}

fn load_registry(workspace: &Path) -> Vec<BgProcessRecord> {
    fs::read_to_string(registry_path(workspace))
        .ok()
        .and_then(|raw| serde_json::from_str(&raw).ok())
        .unwrap_or_default()
}

fn save_registry(workspace: &Path, list: &[BgProcessRecord]) {
    if let Ok(raw) = serde_json::to_string_pretty(list) {
        let _ = fsutil::atomic_write(&registry_path(workspace), raw.as_bytes());
    }
}

fn safe_name(raw: &str) -> String {
    raw.chars()
        .map(|c| if c.is_alphanumeric() || c == '_' || c == '-' { c } else { '_' })
        .take(48)
        .collect()
}

/// Lee como máximo los últimos `max_bytes` del log (los logs de dev servers crecen sin límite).
fn read_tail(path: &Path, max_bytes: u64) -> String {
    let Ok(mut f) = File::open(path) else {
        return String::new();
    };
    let len = f.metadata().map(|m| m.len()).unwrap_or(0);
    if len > max_bytes {
        let _ = f.seek(SeekFrom::Start(len - max_bytes));
    }
    let mut buf = Vec::new();
    let _ = f.read_to_end(&mut buf);
    String::from_utf8_lossy(&buf).to_string()
}

/// Inicia un proceso en background (dev server, watcher) con su propio grupo de procesos,
/// redirigiendo salida a `.harness/bg_logs/<name>.log`. El permiso ya se validó en el despachador.
pub async fn tool_bg_start(args: &Value, workspace: &Path) -> String {
    let cmd_str = args.get("command").and_then(|v| v.as_str()).unwrap_or("").trim();
    if cmd_str.is_empty() {
        return "[ERROR] `bg_start` requiere el parámetro `command`.".to_string();
    }
    let name = safe_name(args.get("name").and_then(|v| v.as_str()).unwrap_or("bg_server"));

    // Si ya existe uno con el mismo nombre, se detiene antes de relanzar.
    let mut reg = load_registry(workspace);
    if let Some(prev) = reg.iter().find(|r| r.name == name) {
        kill_recorded(prev);
    }

    let logs_dir = workspace.join(".harness").join("bg_logs");
    if let Err(e) = fs::create_dir_all(&logs_dir) {
        return format!("[ERROR] No se pudo crear {:?}: {}", logs_dir, e);
    }
    let log_path = logs_dir.join(format!("{}.log", name));
    let stdout_file = match File::create(&log_path) {
        Ok(f) => f,
        Err(e) => return format!("[ERROR] No se pudo crear el log {:?}: {}", log_path, e),
    };
    let stderr_file = match stdout_file.try_clone() {
        Ok(f) => f,
        Err(e) => return format!("[ERROR] No se pudo clonar el descriptor de log: {}", e),
    };

    let mut command = crate::tools::proc::std_shell_command(cmd_str);
    command
        .current_dir(workspace)
        .stdin(Stdio::null())
        .stdout(Stdio::from(stdout_file))
        .stderr(Stdio::from(stderr_file));
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        command.process_group(0);
    }
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        command.creation_flags(0x0000_0200 | 0x0800_0000);
    }

    match command.spawn() {
        Ok(mut child) => {
            let pid = child.id();
            tokio::time::sleep(Duration::from_millis(1200)).await;
            let initial_logs: String = read_tail(&log_path, 8192)
                .lines()
                .take(25)
                .collect::<Vec<_>>()
                .join("\n");

            if let Ok(Some(exit_status)) = child.try_wait() {
                return format!(
                    "⚠️ [bg_start] El proceso `{}` (PID {}) terminó prematuramente con estado {}.\n\
                     Logs iniciales:\n{}",
                    name, pid, exit_status, initial_logs
                );
            }

            reg.retain(|r| r.name != name);
            remember_session_pid(pid);
            reg.push(BgProcessRecord {
                name: name.clone(),
                pid,
                command: cmd_str.to_string(),
                log_file: log_path.to_string_lossy().to_string(),
                started: process_start(pid).unwrap_or(0),
            });
            save_registry(workspace, &reg);

            format!(
                "✅ [bg_start] Proceso `{}` ejecutándose en segundo plano (PID: {}).\n\
                 📄 Archivo de log: `{}`\n\
                 📋 Salida inicial:\n{}",
                name,
                pid,
                log_path.display(),
                if initial_logs.trim().is_empty() {
                    "(Sin salida en los primeros 1200ms — proceso activo)".to_string()
                } else {
                    initial_logs
                }
            )
        }
        Err(e) => format!("[ERROR] Falló el arranque en background de `{}`: {}", cmd_str, e),
    }
}

/// Últimas líneas del log de un proceso en background.
pub fn tool_bg_logs(args: &Value, workspace: &Path) -> String {
    let name = safe_name(args.get("name").and_then(|v| v.as_str()).unwrap_or("bg_server"));
    let tail_lines = args
        .get("tail_lines")
        .and_then(|v| v.as_u64())
        .unwrap_or(50)
        .clamp(1, 400) as usize;

    let reg = load_registry(workspace);
    let rec = reg.iter().find(|r| r.name == name);
    // El log siempre vive en .harness/bg_logs (no se confía en rutas del registro)
    let log_path = workspace.join(".harness").join("bg_logs").join(format!("{}.log", name));

    if !log_path.exists() {
        let active: Vec<String> = reg.iter().map(|r| format!("{} (PID {})", r.name, r.pid)).collect();
        return format!("[ERROR] No existe log para `{}`. Procesos registrados: {:?}", name, active);
    }

    let content = read_tail(&log_path, 256 * 1024);
    let lines: Vec<&str> = content.lines().collect();
    let start = lines.len().saturating_sub(tail_lines);
    let tail = lines[start..].join("\n");
    let pid_info = rec
        .map(|r| format!("PID registrado: {} (`{}`)", r.pid, r.command))
        .unwrap_or_else(|| "PID no registrado".to_string());

    format!(
        "[bg_logs: `{}` | {} | Mostrando últimas {} de {} líneas]\n{}",
        name,
        pid_info,
        lines.len() - start,
        lines.len(),
        if tail.trim().is_empty() { "(Log vacío)" } else { &tail }
    )
}

/// Detiene (con todo su árbol) un proceso **registrado** por `bg_start`. Ya no acepta PIDs
/// arbitrarios: antes un modelo podía matar cualquier proceso del sistema.
pub fn tool_bg_kill(args: &Value, workspace: &Path) -> String {
    let name = safe_name(args.get("name").and_then(|v| v.as_str()).unwrap_or(""));
    let explicit_pid = args.get("pid").and_then(|v| v.as_u64()).map(|p| p as u32);

    let mut reg = load_registry(workspace);
    let target = reg
        .iter()
        .find(|r| (!name.is_empty() && r.name == name) || Some(r.pid) == explicit_pid)
        .cloned();

    let Some(rec) = target else {
        let active: Vec<String> = reg.iter().map(|r| r.name.clone()).collect();
        return format!(
            "[ERROR] No se encontró proceso en background con name=`{}` ni pid explícito (solo procesos registrados por bg_start: {:?}).",
            name, active
        );
    };

    let killed = kill_recorded(&rec);
    reg.retain(|r| r.name != rec.name);
    save_registry(workspace, &reg);
    if !killed {
        return format!(
            "[bg_kill] `{}` (PID {}) ya no estaba en ejecución; se quitó del registro.",
            rec.name, rec.pid
        );
    }
    format!(
        "🛑 [bg_kill] Proceso `{}` (PID {}) finalizado.\nDetalle del sistema: árbol de procesos terminado",
        rec.name, rec.pid
    )
}

/// PIDs lanzados por ESTE proceso `oai`: al salir solo se matan estos (un PID de una sesión
/// anterior pudo reciclarse y pertenecer hoy a un proceso ajeno).
static SESSION_PIDS: std::sync::Mutex<Vec<u32>> = std::sync::Mutex::new(Vec::new());

fn remember_session_pid(pid: u32) {
    if let Ok(mut v) = SESSION_PIDS.lock() {
        v.push(pid);
    }
}

/// Detiene los procesos en background que lanzó esta sesión (al salir de la TUI) y los quita
/// del registro. Devuelve cuántos se detuvieron.
pub fn kill_session_processes(workspace: &Path) -> usize {
    let mine: Vec<u32> = SESSION_PIDS.lock().map(|mut v| std::mem::take(&mut *v)).unwrap_or_default();
    if mine.is_empty() {
        return 0;
    }
    let mut reg = load_registry(workspace);
    let mut n = 0;
    reg.retain(|r| {
        if mine.contains(&r.pid) {
            kill_tree(r.pid);
            n += 1;
            false
        } else {
            true
        }
    });
    save_registry(workspace, &reg);
    n
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn kill_refuses_unregistered_pids() {
        let ws = std::env::temp_dir().join(format!("oai_bg_{}", std::process::id()));
        fs::create_dir_all(&ws).unwrap();
        let out = tool_bg_kill(&serde_json::json!({"name": "x", "pid": 1}), &ws);
        assert!(out.starts_with("[ERROR]"), "{}", out);
        let _ = fs::remove_dir_all(&ws);
    }
}
