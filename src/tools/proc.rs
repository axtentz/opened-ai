//! Ejecución de procesos externos sin bloquear el runtime de tokio:
//! timeout, matado del árbol completo de procesos y captura acotada (cabeza + cola) de la salida.

use std::process::Stdio;
use std::time::Duration;
use tokio::io::{AsyncRead, AsyncReadExt};
use tokio::process::Command;

type BoundedRead = (Vec<u8>, Vec<u8>, bool);

pub struct ProcOutput {
    pub code: Option<i32>,
    pub stdout: String,
    pub stderr: String,
    pub timed_out: bool,
    #[allow(dead_code)]
    pub truncated: bool,
}

/// Construye el comando de shell nativo (PowerShell en Windows, `sh -c` en Unix).
pub fn shell_command(cmd: &str) -> Command {
    if cfg!(windows) {
        let mut c = Command::new("powershell");
        c.args(["-NoProfile", "-NonInteractive", "-Command", cmd]);
        c
    } else {
        let mut c = Command::new("sh");
        c.args(["-c", cmd]);
        c
    }
}

/// Aísla el proceso en su propio grupo para poder matar a todos sus hijos.
pub fn isolate_process_group(cmd: &mut Command) {
    #[cfg(unix)]
    {
        cmd.process_group(0);
    }
    #[cfg(windows)]
    {
        // CREATE_NEW_PROCESS_GROUP | CREATE_NO_WINDOW
        cmd.creation_flags(0x0000_0200 | 0x0800_0000);
    }
}

/// Mata el árbol de procesos con raíz en `pid` (best effort, multiplataforma).
pub fn kill_tree(pid: u32) {
    if cfg!(windows) {
        let _ = std::process::Command::new("taskkill")
            .args(["/PID", &pid.to_string(), "/T", "/F"])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
    } else {
        // Grupo de procesos (pgid == pid gracias a process_group(0)); fallback al pid simple.
        let _ = std::process::Command::new("kill")
            .args(["-9", &format!("-{}", pid)])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
        let _ = std::process::Command::new("kill")
            .args(["-9", &pid.to_string()])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
    }
}

/// Lee un stream completo conservando solo los primeros `head` y los últimos `tail` bytes.
async fn read_bounded<R: AsyncRead + Unpin>(mut r: R, head: usize, tail: usize) -> BoundedRead {
    let mut first = Vec::new();
    let mut last: std::collections::VecDeque<u8> = std::collections::VecDeque::new();
    let mut truncated = false;
    let mut buf = [0u8; 8192];
    loop {
        match r.read(&mut buf).await {
            Ok(0) | Err(_) => break,
            Ok(n) => {
                for &b in &buf[..n] {
                    if first.len() < head {
                        first.push(b);
                    } else {
                        last.push_back(b);
                        if last.len() > tail {
                            last.pop_front();
                            truncated = true;
                        }
                    }
                }
            }
        }
    }
    (first, last.into_iter().collect(), truncated)
}

fn join_bounded(head: Vec<u8>, tail: Vec<u8>, truncated: bool) -> String {
    let h = String::from_utf8_lossy(&head).to_string();
    let t = String::from_utf8_lossy(&tail).to_string();
    if truncated {
        format!("{}\n... [salida intermedia omitida] ...\n{}", h, t)
    } else {
        format!("{}{}", h, t)
    }
}

/// Ejecuta `cmd` con timeout. `max_bytes` acota lo retenido por stream (1/3 cabeza, 2/3 cola,
/// porque los errores y tracebacks viven al final).
pub async fn run(mut cmd: Command, timeout: Duration, max_bytes: usize) -> std::io::Result<ProcOutput> {
    cmd.stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    isolate_process_group(&mut cmd);
    let mut child = cmd.spawn()?;
    let pid = child.id();
    let head = (max_bytes / 3).max(256);
    let tail = max_bytes.saturating_sub(head).max(512);
    let out_task = child.stdout.take().map(|s| tokio::spawn(read_bounded(s, head, tail)));
    let err_task = child.stderr.take().map(|s| tokio::spawn(read_bounded(s, head, tail)));

    let (code, timed_out) = match tokio::time::timeout(timeout, child.wait()).await {
        Ok(Ok(status)) => (status.code(), false),
        Ok(Err(e)) => return Err(e),
        Err(_) => {
            if let Some(p) = pid {
                kill_tree(p);
            }
            let _ = child.kill().await;
            (None, true)
        }
    };

    // Un nieto en background puede mantener abiertos los pipes: no esperar indefinidamente.
    let collect = |t: Option<tokio::task::JoinHandle<BoundedRead>>| async move {
        match t {
            Some(h) => {
                let abort = h.abort_handle();
                match tokio::time::timeout(Duration::from_secs(3), h).await {
                    Ok(Ok(v)) => v,
                    _ => {
                        abort.abort();
                        (Vec::new(), Vec::new(), false)
                    }
                }
            }
            None => (Vec::new(), Vec::new(), false),
        }
    };
    let (oh, ot, otr) = collect(out_task).await;
    let (eh, et, etr) = collect(err_task).await;

    Ok(ProcOutput {
        code,
        stdout: join_bounded(oh, ot, otr),
        stderr: join_bounded(eh, et, etr),
        timed_out,
        truncated: otr || etr,
    })
}

/// Atajo para comandos auxiliares (git, compiladores) con argumentos explícitos.
pub async fn run_args(
    program: &str,
    args: &[&str],
    cwd: &std::path::Path,
    timeout: Duration,
) -> std::io::Result<ProcOutput> {
    let mut c = Command::new(program);
    c.args(args).current_dir(cwd);
    run(c, timeout, 256 * 1024).await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn timeout_kills_long_running_command() {
        let cmd = if cfg!(windows) { "Start-Sleep -Seconds 20" } else { "sleep 20" };
        let t0 = std::time::Instant::now();
        let out = run(shell_command(cmd), Duration::from_millis(800), 4096).await.unwrap();
        assert!(out.timed_out);
        assert!(t0.elapsed() < Duration::from_secs(10));
    }

    #[tokio::test]
    async fn bounded_output_keeps_head_and_tail() {
        let cmd = if cfg!(windows) {
            "1..5000 | ForEach-Object { \"line $_\" }"
        } else {
            "i=1; while [ $i -le 5000 ]; do echo line $i; i=$((i+1)); done"
        };
        let out = run(shell_command(cmd), Duration::from_secs(30), 3000).await.unwrap();
        assert!(out.truncated);
        assert_eq!(out.stdout.lines().next().map(str::trim), Some("line 1"));
        assert!(out.stdout.contains("line 5000"));
        assert!(out.stdout.len() < 4000);
    }
}
