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
    Command::from(std_shell_command(cmd))
}

/// Nadie puede contestar a un editor, un paginador o una petición de credenciales.
const NON_INTERACTIVE_ENV: &[(&str, &str)] = &[
    ("GIT_EDITOR", "true"),
    ("GIT_PAGER", "cat"),
    ("PAGER", "cat"),
    ("GIT_TERMINAL_PROMPT", "0"),
    ("GCM_INTERACTIVE", "never"),
    ("DEBIAN_FRONTEND", "noninteractive"),
];

/// PowerShell 5.1 escribe en la página de códigos OEM, lee los archivos UTF-8 como ANSI («mÃ¡ximo») y se niega
/// a descargar nada sin confirmación. Nada de esto cambia lo que hace el comando.
const POWERSHELL_SETUP: &str = "[Console]::OutputEncoding=New-Object Text.UTF8Encoding $false;\
    $PSDefaultParameterValues['Get-Content:Encoding']='UTF8';\
    $PSDefaultParameterValues['Invoke-WebRequest:UseBasicParsing']=$true;";

pub fn std_shell_command(cmd: &str) -> std::process::Command {
    let mut c = if cfg!(windows) {
        let utf8 = format!("{}{}", POWERSHELL_SETUP, cmd);
        let mut c = std::process::Command::new("powershell");
        c.args(["-NoProfile", "-NonInteractive", "-Command", &utf8]);
        c
    } else {
        let mut c = std::process::Command::new("sh");
        c.args(["-c", cmd]);
        c
    };
    c.envs(NON_INTERACTIVE_ENV.iter().copied());
    c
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
        #[cfg(unix)]
        kill_tree_unix(pid);
    }
}

/// Señal directa por syscall (sin depender del binario `kill`, cuya sintaxis `kill -9 -PGID`
/// varía entre procps/util-linux/busybox y llegó a no matar el grupo o a afectar procesos ajenos).
/// Solo se mata el grupo si `pid` es líder de su propio grupo y ese grupo NO es el del harness.
#[cfg(unix)]
fn kill_tree_unix(pid: u32) {
    let Ok(pid) = i32::try_from(pid) else { return };
    if pid <= 1 {
        return;
    }
    // SAFETY: getpgid/kill son syscalls sin efectos sobre la memoria del proceso.
    unsafe {
        let own_group = libc::getpgid(0);
        let target_group = libc::getpgid(pid);
        if target_group == pid && target_group != own_group {
            libc::kill(-target_group, libc::SIGKILL);
        }
        libc::kill(pid, libc::SIGKILL);
    }
}

/// Ata a este proceso todo lo que lance: si `oai` muere de golpe (límite de tiempo, cierre forzado), Windows
/// cierra también sus navegadores y servidores. En Unix no hay equivalente y no hace nada.
pub fn tie_children_to_this_process() -> bool {
    #[cfg(windows)]
    {
        use std::ffi::c_void;
        #[repr(C)]
        #[derive(Default)]
        struct ExtendedLimits {
            process_time: i64,
            job_time: i64,
            flags: u32,
            min_ws: usize,
            max_ws: usize,
            active: u32,
            affinity: usize,
            priority: u32,
            scheduling: u32,
            io: [u64; 6],
            memory: [usize; 4],
        }
        #[link(name = "kernel32")]
        extern "system" {
            fn CreateJobObjectW(attrs: *const c_void, name: *const u16) -> *mut c_void;
            fn SetInformationJobObject(job: *mut c_void, class: i32, info: *const c_void, len: u32) -> i32;
            fn AssignProcessToJobObject(job: *mut c_void, process: *mut c_void) -> i32;
            fn GetCurrentProcess() -> *mut c_void;
        }
        const EXTENDED_LIMITS: i32 = 9;
        const KILL_ON_JOB_CLOSE: u32 = 0x2000;
        let info = ExtendedLimits { flags: KILL_ON_JOB_CLOSE, ..Default::default() };
        // SAFETY: `info` tiene la disposición de JOBOBJECT_EXTENDED_LIMIT_INFORMATION y vive durante la llamada.
        // El handle se deja abierto a propósito: al cerrarlo el sistema, cuando muere `oai`, termina el grupo.
        unsafe {
            let job = CreateJobObjectW(std::ptr::null(), std::ptr::null());
            !job.is_null()
                && SetInformationJobObject(
                    job,
                    EXTENDED_LIMITS,
                    &info as *const ExtendedLimits as *const c_void,
                    std::mem::size_of::<ExtendedLimits>() as u32,
                ) != 0
                && AssignProcessToJobObject(job, GetCurrentProcess()) != 0
        }
    }
    #[cfg(not(windows))]
    false
}

type SharedRead = std::sync::Arc<std::sync::Mutex<BoundedRead>>;

/// Lee un stream completo conservando solo los primeros `head` y los últimos `tail` bytes. Lo leído
/// queda en `out` según llega: si hay que dejar de esperar, no se pierde.
async fn read_bounded<R: AsyncRead + Unpin>(mut r: R, head: usize, tail: usize, out: SharedRead) {
    let mut buf = [0u8; 8192];
    loop {
        match r.read(&mut buf).await {
            Ok(0) | Err(_) => break,
            Ok(n) => {
                let Ok(mut o) = out.lock() else { break };
                let to_head = n.min(head.saturating_sub(o.0.len()));
                o.0.extend_from_slice(&buf[..to_head]);
                o.1.extend_from_slice(&buf[to_head..n]);
                if o.1.len() > tail {
                    let extra = o.1.len() - tail;
                    o.1.drain(..extra);
                    o.2 = true;
                }
            }
        }
    }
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
    let (out_buf, err_buf) = (SharedRead::default(), SharedRead::default());
    let out_task = child.stdout.take().map(|s| tokio::spawn(read_bounded(s, head, tail, out_buf.clone())));
    let err_task = child.stderr.take().map(|s| tokio::spawn(read_bounded(s, head, tail, err_buf.clone())));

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

    // Un nieto en background puede mantener abiertos los pipes: no esperar indefinidamente, pero
    // entregar siempre lo que ya se leyó.
    let collect = |t: Option<tokio::task::JoinHandle<()>>, buf: SharedRead| async move {
        if let Some(h) = t {
            let abort = h.abort_handle();
            if tokio::time::timeout(Duration::from_secs(3), h).await.is_err() {
                abort.abort();
            }
        }
        buf.lock().map(|mut b| std::mem::take(&mut *b)).unwrap_or_default()
    };
    let (oh, ot, otr) = collect(out_task, out_buf).await;
    let (eh, et, etr) = collect(err_task, err_buf).await;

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
    async fn output_survives_a_child_that_keeps_the_pipe_open() {
        let cmd = if cfg!(windows) {
            "echo listo; Start-Process -NoNewWindow ping -ArgumentList '-n','9','127.0.0.1'"
        } else {
            "echo listo; sleep 8 &"
        };
        let o = run(shell_command(cmd), Duration::from_secs(60), 4096).await.unwrap();
        assert!(o.stdout.contains("listo"), "{:?}", o.stdout);
        assert_eq!(o.code, Some(0));
    }

    #[tokio::test]
    async fn files_read_from_the_shell_keep_their_accents() {
        let f = std::env::temp_dir().join(format!("oai_acentos_{}.md", std::process::id()));
        std::fs::write(&f, "máximo 40 minutos ✓\n").unwrap();
        let o = run(shell_command(&format!("cat '{}'", f.display())), Duration::from_secs(30), 4096).await.unwrap();
        assert!(o.stdout.contains("máximo 40 minutos ✓"), "{:?}", o.stdout);
        let _ = std::fs::remove_file(&f);
    }

    #[tokio::test]
    async fn shell_keeps_accents_exit_codes_and_never_opens_an_editor() {
        let t = Duration::from_secs(30);
        let (a, b, c) = tokio::join!(
            run(shell_command("echo 'año ñandú ✓'"), t, 4096),
            run(shell_command("exit 3"), t, 4096),
            run(shell_command("git var GIT_EDITOR"), t, 4096)
        );
        let a = a.unwrap();
        assert_eq!((a.stdout.trim(), a.code), ("año ñandú ✓", Some(0)));
        assert_eq!(b.unwrap().code, Some(3));
        assert_eq!(c.unwrap().stdout.trim(), "true");
    }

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

    /// ¿Proceso vivo y no zombie? (Linux)
    #[cfg(target_os = "linux")]
    fn alive(pid: i32) -> bool {
        match std::fs::read_to_string(format!("/proc/{}/stat", pid)) {
            Ok(stat) => stat.rsplit(')').next().and_then(|r| r.split_whitespace().next()) != Some("Z"),
            Err(_) => false,
        }
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn timeout_kills_grandchildren_but_never_foreign_processes() {
        // Proceso ajeno en el MISMO grupo que el harness: debe sobrevivir siempre
        let mut sibling = std::process::Command::new("sleep").arg("30").spawn().unwrap();
        let marker = std::env::temp_dir().join(format!("oai_gc_{}", std::process::id()));
        let cmd = format!("sleep 30 & echo $! > {}; wait", marker.display());
        let out = run(shell_command(&cmd), Duration::from_millis(800), 4096).await.unwrap();
        assert!(out.timed_out);
        let gc: i32 = std::fs::read_to_string(&marker).unwrap().trim().parse().unwrap();
        std::thread::sleep(Duration::from_millis(300));
        let gc_alive = alive(gc);
        let sib_alive = sibling.try_wait().unwrap().is_none();
        let _ = sibling.kill();
        let _ = sibling.wait();
        let _ = std::fs::remove_file(&marker);
        assert!(!gc_alive, "el nieto debió morir con su grupo de procesos");
        assert!(sib_alive, "un proceso ajeno al comando jamás debe recibir la señal");
    }
}

