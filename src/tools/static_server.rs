//! `serve_folder`: sirve una carpeta del workspace en 127.0.0.1 para abrirla en un navegador. Evita que
//! cada agente tenga que montar (y luego cerrar) su propio servidor, algo en lo que los modelos pequeños
//! se atascan. Solo lectura, solo este equipo, y termina con `oai`.

use crate::core::sandbox::{self, Access};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};

fn running() -> &'static Mutex<HashMap<PathBuf, u16>> {
    static R: OnceLock<Mutex<HashMap<PathBuf, u16>>> = OnceLock::new();
    R.get_or_init(Default::default)
}

pub async fn tool_serve_folder(raw: &str, workspace: &Path) -> String {
    let asked = match sandbox::resolve(workspace, if raw.trim().is_empty() { "." } else { raw.trim() }, Access::Read, &[]) {
        Ok(p) => p,
        Err(e) => return e,
    };
    // Si piden un archivo, se sirve su carpeta y se devuelve la URL de ese archivo
    let (dir, file) = if asked.is_file() {
        let name = asked.file_name().map(|n| n.to_string_lossy().to_string()).unwrap_or_default();
        (asked.parent().unwrap_or(workspace).to_path_buf(), name)
    } else {
        let index = if asked.join("index.html").is_file() { "index.html" } else { "" };
        (asked.clone(), index.to_string())
    };
    let Ok(root) = dir.canonicalize() else {
        return format!("[ERROR serve_folder]: no existe la carpeta `{}`", raw);
    };
    let known = running().lock().ok().and_then(|m| m.get(&root).copied());
    let alive = match known {
        Some(p) => TcpStream::connect(("127.0.0.1", p)).await.is_ok(),
        None => false,
    };
    let port = match known.filter(|_| alive) {
        Some(p) => p,
        None => {
            let listener = match TcpListener::bind("127.0.0.1:0").await {
                Ok(l) => l,
                Err(e) => return format!("[ERROR serve_folder]: {}", e),
            };
            let port = listener.local_addr().map(|a| a.port()).unwrap_or(0);
            let served = root.clone();
            tokio::spawn(async move {
                while let Ok((sock, _)) = listener.accept().await {
                    let root = served.clone();
                    tokio::spawn(async move {
                        let _ = tokio::time::timeout(Duration::from_secs(30), answer(sock, &root, port)).await;
                    });
                }
            });
            if let Ok(mut m) = running().lock() {
                m.insert(root.clone(), port);
            }
            port
        }
    };
    let mut out = format!("URL: http://127.0.0.1:{}/{}\nSirve `{}` en vivo: los cambios se ven al recargar. No hay que cerrarlo.", port, encode(&file), raw);
    if file.is_empty() {
        let mut pages: Vec<String> = std::fs::read_dir(&root)
            .into_iter()
            .flatten()
            .flatten()
            .map(|e| e.file_name().to_string_lossy().to_string())
            .filter(|n| n.ends_with(".html"))
            .collect();
        pages.sort();
        out.push_str(&format!("\n⚠️ No hay `index.html` en esa carpeta. Páginas: {}", if pages.is_empty() { "ninguna".into() } else { pages.join(", ") }));
    }
    out
}

fn encode(s: &str) -> String {
    s.bytes()
        .map(|b| if b.is_ascii_alphanumeric() || b"-._~/".contains(&b) { (b as char).to_string() } else { format!("%{:02X}", b) })
        .collect()
}

fn decode(s: &str) -> String {
    let b = s.as_bytes();
    let (mut out, mut i) = (Vec::with_capacity(b.len()), 0);
    while i < b.len() {
        let hex = (b[i] == b'%').then(|| s.get(i + 1..i + 3).and_then(|h| u8::from_str_radix(h, 16).ok())).flatten();
        out.push(hex.unwrap_or(b[i]));
        i += if hex.is_some() { 3 } else { 1 };
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// Archivo que corresponde a la ruta pedida: dentro de la carpeta y sin archivos ocultos (`.env`, `.git`).
fn locate(root: &Path, url_path: &str) -> Option<PathBuf> {
    let clean = decode(url_path.split(['?', '#']).next()?).replace('\\', "/");
    let rel = clean.trim_start_matches('/');
    if rel.split('/').any(|c| c.starts_with('.') || c.contains(':')) {
        return None;
    }
    let mut p = root.join(rel);
    if p.is_dir() {
        p = p.join("index.html");
    }
    let real = p.canonicalize().ok()?;
    (real.starts_with(root) && real.is_file()).then_some(real)
}

fn mime(p: &Path) -> &'static str {
    match p.extension().map(|e| e.to_string_lossy().to_lowercase()).as_deref() {
        Some("html" | "htm") => "text/html; charset=utf-8",
        Some("css") => "text/css; charset=utf-8",
        Some("js" | "mjs") => "text/javascript; charset=utf-8",
        Some("json" | "map") => "application/json; charset=utf-8",
        Some("svg") => "image/svg+xml",
        Some("png") => "image/png",
        Some("jpg" | "jpeg") => "image/jpeg",
        Some("gif") => "image/gif",
        Some("webp") => "image/webp",
        Some("ico") => "image/x-icon",
        Some("woff2") => "font/woff2",
        Some("wasm") => "application/wasm",
        Some("txt" | "md") => "text/plain; charset=utf-8",
        _ => "application/octet-stream",
    }
}

async fn answer(mut sock: TcpStream, root: &Path, port: u16) -> std::io::Result<()> {
    let mut head = Vec::new();
    let mut buf = [0u8; 4096];
    while !head.windows(4).any(|w| w == b"\r\n\r\n") {
        let n = sock.read(&mut buf).await?;
        if n == 0 || head.len() > 32 * 1024 {
            return Ok(());
        }
        head.extend_from_slice(&buf[..n]);
    }
    let head = String::from_utf8_lossy(&head).into_owned();
    let mut first = head.lines().next().unwrap_or("").split_whitespace();
    let (method, path) = (first.next().unwrap_or(""), first.next().unwrap_or("/"));
    // Una web externa no debe poder leer la carpeta apuntando su dominio a 127.0.0.1
    let host = head.lines().find_map(|l| l.split_once(':').filter(|(k, _)| k.eq_ignore_ascii_case("host")).map(|(_, v)| v.trim().to_string()));
    let local = host.is_some_and(|h| h == format!("127.0.0.1:{}", port) || h == format!("localhost:{}", port));

    let (status, kind, body) = if !local {
        ("403 Forbidden", "text/plain", b"solo local".to_vec())
    } else if method != "GET" && method != "HEAD" {
        ("405 Method Not Allowed", "text/plain", b"solo lectura".to_vec())
    } else if path == "/favicon.ico" && locate(root, path).is_none() {
        // El navegador lo pide siempre: sin esto parecería un error de la página
        ("204 No Content", "image/x-icon", Vec::new())
    } else {
        match locate(root, path) {
            Some(p) => match tokio::fs::read(&p).await {
                Ok(b) => ("200 OK", mime(&p), b),
                Err(_) => ("404 Not Found", "text/plain", b"no encontrado".to_vec()),
            },
            None => ("404 Not Found", "text/plain", b"no encontrado".to_vec()),
        }
    };
    let head = format!(
        "HTTP/1.1 {}\r\nContent-Type: {}\r\nContent-Length: {}\r\nCache-Control: no-store\r\nX-Content-Type-Options: nosniff\r\nConnection: close\r\n\r\n",
        status,
        kind,
        body.len()
    );
    sock.write_all(head.as_bytes()).await?;
    if method != "HEAD" {
        sock.write_all(&body).await?;
    }
    sock.shutdown().await
}

#[cfg(test)]
mod tests {
    use super::*;

    async fn get(port: u16, path: &str, host: &str) -> String {
        let mut s = TcpStream::connect(("127.0.0.1", port)).await.unwrap();
        s.write_all(format!("GET {} HTTP/1.1\r\nHost: {}\r\n\r\n", path, host).as_bytes()).await.unwrap();
        let mut out = Vec::new();
        s.read_to_end(&mut out).await.unwrap();
        String::from_utf8_lossy(&out).into_owned()
    }

    #[tokio::test]
    async fn serves_the_folder_and_nothing_else() {
        let ws = std::env::temp_dir().join(format!("oai_serve_{}", std::process::id()));
        std::fs::create_dir_all(ws.join("web/css")).unwrap();
        std::fs::write(ws.join("web/index.html"), "<h1>Hola ñ</h1>").unwrap();
        std::fs::write(ws.join("web/css/a b.css"), "b{}").unwrap();
        std::fs::write(ws.join("web/.env"), "CLAVE=1").unwrap();
        std::fs::write(ws.join("secreto.txt"), "fuera").unwrap();
        let out = tool_serve_folder("web", &ws).await;
        assert!(out.contains("/index.html"), "{}", out);
        let port: u16 = out.split("127.0.0.1:").nth(1).unwrap().split('/').next().unwrap().parse().unwrap();
        let me = format!("127.0.0.1:{}", port);
        assert!(get(port, "/", &me).await.contains("Hola ñ"));
        assert!(get(port, "/css/a%20b.css?v=1", &me).await.contains("text/css"));
        for p in ["/.env", "/../secreto.txt", "/%2e%2e/secreto.txt", "/..%5Csecreto.txt", "/no.html"] {
            assert!(get(port, p, &me).await.starts_with("HTTP/1.1 404"), "{}", p);
        }
        assert!(get(port, "/", "malo.example").await.starts_with("HTTP/1.1 403"));
        assert!(get(port, "/favicon.ico", &me).await.starts_with("HTTP/1.1 204"));
        assert!(tool_serve_folder("web/index.html", &ws).await.contains(&me), "reutiliza el servidor");
        assert!(!tool_serve_folder("../..", &ws).await.contains("URL:"));
        let _ = std::fs::remove_dir_all(&ws);
    }
}
