use crate::config::{ServerConfig, ViewportSpec, VisionConfig};
use crate::tools::{cdp, proc};
use base64::engine::general_purpose::STANDARD as BASE64;
use base64::Engine;
use regex::Regex;
use reqwest::Client;
use serde_json::{json, Value};
use std::fs;
use std::path::{Path, PathBuf};
use std::time::Duration;

const BROWSER_TIMEOUT: Duration = Duration::from_secs(60);

/// Flags de Chrome headless. El sandbox del renderer se mantiene activo (el contenido es no
/// confiable); solo se desactiva si `OPENED_AI_CHROME_NO_SANDBOX=1` (p. ej. dentro de Docker como root).
pub fn browser_flags() -> Vec<&'static str> {
    let mut f = vec!["--headless=new", "--disable-gpu", "--hide-scrollbars", "--no-first-run", "--disable-extensions"];
    if std::env::var("OPENED_AI_CHROME_NO_SANDBOX").map(|v| v == "1").unwrap_or(false) {
        f.push("--no-sandbox");
    }
    f
}

/// Herramienta `vision_inspect`. Tres capas, de más a menos confiable:
/// 1. **Mediciones del navegador** (deterministas): abre la URL/`.html` en Chrome/Edge/Chromium
///    con el viewport emulado por CDP y mide scroll horizontal, desbordes, contraste WCAG, anclas
///    rotas, errores de consola… No dependen de ningún modelo.
/// 2. **Captura PNG** en `.harness/screenshots/` (o una imagen `.png/.jpg/.webp` existente).
/// 3. **Dictamen visual** de un modelo multimodal (`vision.model`, servido con `--mmproj`).
///    Antes de enviar la imagen se consulta `/props` del servidor; si el modelo no acepta imágenes
///    o la llamada falla, la herramienta lo dice explícitamente y (por defecto) devuelve `[ERROR`,
///    para que nadie reporte una verificación visual que no ocurrió.
///
/// `agent_model`: modelo del agente que invoca (respaldo si `vision.model` está vacío).
/// `confine`: `None` para rutas que da el humano (CLI, `/vision`); `Some(extra_read)` cuando la
/// ruta la elige un modelo (tool o MCP): se confina al workspace y se rechaza `file://`.
pub async fn tool_vision_inspect(
    args: &Value,
    workspace: &Path,
    server: &ServerConfig,
    vision: &VisionConfig,
    agent_model: Option<&str>,
    confine: Option<&[PathBuf]>,
) -> String {
    let raw_target = args.get("target").and_then(|v| v.as_str()).unwrap_or("").trim();
    if raw_target.is_empty() {
        return "[ERROR vision_inspect]: Falta el parámetro obligatorio `target` (URL, ruta a archivo .html o ruta a imagen .png/.jpg).".to_string();
    }

    let viewport_arg = args.get("viewport").and_then(|v| v.as_str()).unwrap_or("");
    let Some((vp_label, vp)) = vision.resolve_viewport(viewport_arg) else {
        return format!(
            "[ERROR vision_inspect]: viewport `{}` no existe. Usa uno de: {} — o dimensiones `ANCHOxALTO` (p. ej. `390x844`).",
            viewport_arg,
            vision.viewport_names().join(", ")
        );
    };

    let custom_prompt = args
        .get("prompt")
        .and_then(|v| v.as_str())
        .filter(|s| !s.trim().is_empty())
        .unwrap_or("Analiza visualmente esta captura de pantalla o diagrama. Identifica problemas de diseño, alineación, textos cortados o superpuestos, bajo contraste, roturas de responsiveness o errores visuales, y propón mejoras concretas de CSS/HTML.");

    let vision_model = resolve_vision_model(args, vision, agent_model);

    let is_url = raw_target.starts_with("http://") || raw_target.starts_with("https://");
    let resolved_path = match confine {
        Some(_) if raw_target.starts_with("file://") => {
            return "[ERROR vision_inspect]: `file://` no está permitido; usa una ruta relativa al workspace.".to_string();
        }
        Some(extra_read) if !is_url => {
            match crate::core::sandbox::resolve(workspace, raw_target, crate::core::sandbox::Access::Read, extra_read) {
                Ok(p) => p,
                Err(e) => return e,
            }
        }
        _ => resolve_local_path(workspace, raw_target),
    };
    let ext = resolved_path
        .extension()
        .and_then(|e| e.to_str())
        .unwrap_or("")
        .to_lowercase();
    let is_direct_image = matches!(ext.as_str(), "png" | "jpg" | "jpeg" | "webp");

    // (ruta de la imagen, bloque de mediciones/telemetría, descripción del modo de captura)
    let (image_path, measurements, capture_mode) = if is_direct_image {
        if !resolved_path.exists() {
            return format!("[ERROR vision_inspect]: No existe el archivo de imagen {:?}", resolved_path);
        }
        (
            resolved_path.clone(),
            "📷 Imagen existente en disco: no hay página que medir (solo análisis visual).".to_string(),
            "imagen directa".to_string(),
        )
    } else {
        let target_url = if is_url || raw_target.starts_with("file://") {
            raw_target.to_string()
        } else {
            if !resolved_path.exists() {
                return format!("[ERROR vision_inspect]: No se encontró el archivo HTML local {:?}", resolved_path);
            }
            let abs = fs::canonicalize(&resolved_path).unwrap_or(resolved_path.clone());
            let clean_abs = abs.to_string_lossy().replace("\\\\?\\", "").replace('\\', "/");
            format!("file:///{}", clean_abs.trim_start_matches('/'))
        };

        let browser = match find_browser(&vision.browser_path) {
            Ok(b) => b,
            Err(e) => return format!("[ERROR vision_inspect]: {}", e),
        };

        let screenshots_dir = workspace.join(".harness").join("screenshots");
        let _ = fs::create_dir_all(&screenshots_dir);
        let screenshot_file = screenshots_dir.join(format!("capture_{}.png", vp_label));
        let static_line = static_telemetry(&resolved_path);

        let mut cdp_failure: Option<String> = None;
        let mut captured: Option<(String, String)> = None;
        if vision.emulate_viewport {
            let flags = browser_flags();
            match cdp::inspect_page(&browser, &flags, &target_url, &vp, vision.settle_ms, vision.full_page, BROWSER_TIMEOUT).await {
                Ok(report) => match fs::write(&screenshot_file, &report.screenshot_png) {
                    Ok(_) => {
                        let m = cdp::format_measurements(&report.metrics, &vp_label, &vp, &report.console_errors, &report.notes);
                        captured = Some((format!("{}{}", m, static_line), "viewport emulado por CDP".to_string()));
                    }
                    Err(e) => cdp_failure = Some(format!("no se pudo guardar la captura: {}", e)),
                },
                Err(e) => cdp_failure = Some(e),
            }
        }

        match captured {
            Some((m, mode)) => (screenshot_file, m, mode),
            None => {
                // Respaldo: captura clásica con --window-size (sin mediciones del DOM renderizado).
                if let Err(e) = capture_headless_screenshot(&browser, &target_url, &vp, &screenshot_file).await {
                    let cdp_note = cdp_failure.map(|c| format!(" (CDP también falló: {})", c)).unwrap_or_default();
                    return format!("[ERROR vision_inspect capturando pantalla]: {}{}", e, cdp_note);
                }
                let dom = legacy_dom_telemetry(&browser, &target_url, &resolved_path).await;
                let cause = match &cdp_failure {
                    Some(c) => format!("la emulación CDP falló ({})", c),
                    None => "`vision.emulate_viewport: false`".to_string(),
                };
                let warn = format!(
                    "⚠️ Sin mediciones del navegador: {}. Captura clásica con `--window-size`: Chrome headless no baja de \
                     ~500px de ancho, así que una captura «móvil» NO refleja un móvil real.",
                    cause
                );
                (
                    screenshot_file,
                    format!("{}\n📊 [TELEMETRÍA ESTÁTICA HTML/CSS]:\n{}", warn, dom),
                    "captura clásica (--window-size)".to_string(),
                )
            }
        }
    };

    let img_bytes = match fs::read(&image_path) {
        Ok(b) => b,
        Err(e) => return format!("[ERROR vision_inspect leyendo captura {:?}]: {}", image_path, e),
    };

    let header = format!(
        "• Objetivo: `{}`\n• Viewport: {} ({}x{}) — {}\n• Captura: `{}` ({:.1} KB)",
        raw_target,
        vp_label,
        vp.width,
        vp.height,
        capture_mode,
        image_path.display(),
        (img_bytes.len() as f64) / 1024.0
    );

    let verdict = visual_verdict(server, vision, &vision_model, custom_prompt, &measurements, &image_path, &img_bytes).await;
    compose_report(&header, &measurements, &vision_model, verdict, vision.require_visual_verdict)
}

/// Orden: argumento `vision_model` → `vision.model` → modelo del agente que invoca.
fn resolve_vision_model(args: &Value, vision: &VisionConfig, agent_model: Option<&str>) -> String {
    args.get("vision_model")
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .or_else(|| Some(vision.model.trim()).filter(|s| !s.is_empty()))
        .or_else(|| agent_model.map(str::trim).filter(|s| !s.is_empty()))
        .unwrap_or("")
        .to_string()
}

fn compose_report(header: &str, measurements: &str, model: &str, verdict: Result<String, String>, require_verdict: bool) -> String {
    match verdict {
        Ok(text) => format!(
            "👁️ [REPORTE DE INSPECCIÓN VISUAL (`vision_inspect`)]\n{}\n• Modelo de visión: `{}` (la imagen SÍ fue analizada)\n\n{}\n\n\
             🧠 [DICTAMEN VISUAL DEL MODELO `{}`] (opinión del modelo: si contradice las MEDICIONES, prevalecen las mediciones):\n{}",
            header, model, measurements, model, text
        ),
        Err(reason) => {
            let warning = format!(
                "La captura NO fue analizada por ningún modelo de visión: {}.\n\
                 ⛔ NO afirmes nada sobre la apariencia (colores percibidos, alineación, solapamientos, estética) ni inventes valores \
                 que no aparezcan medidos abajo. Basa tu reporte SOLO en las MEDICIONES y declara explícitamente que la \
                 verificación visual no se realizó.",
                reason
            );
            if require_verdict {
                format!("[ERROR vision_inspect: SIN ANÁLISIS VISUAL] {}\n\n{}\n\n{}", warning, header, measurements)
            } else {
                format!("ℹ️ [vision_inspect · SOLO MEDICIONES, sin análisis visual] {}\n\n{}\n\n{}", warning, header, measurements)
            }
        }
    }
}

async fn visual_verdict(
    server: &ServerConfig,
    vision: &VisionConfig,
    model: &str,
    prompt: &str,
    measurements: &str,
    image_path: &Path,
    img_bytes: &[u8],
) -> Result<String, String> {
    if model.is_empty() {
        return Err("no hay modelo de visión configurado (`vision.model`) ni modelo del agente que invoca".into());
    }
    let base_url = if vision.base_url.trim().is_empty() { server.base_url.as_str() } else { vision.base_url.trim() };
    let api_key = if vision.api_key.trim().is_empty() { server.api_key.as_str() } else { vision.api_key.trim() };

    if vision.preflight {
        if let Capability::NoVision(reason) = preflight(base_url, api_key, model, vision.timeout_seconds).await {
            return Err(reason);
        }
    }

    let mime = match image_path.extension().and_then(|e| e.to_str()).unwrap_or("png").to_lowercase().as_str() {
        "jpg" | "jpeg" => "image/jpeg",
        "webp" => "image/webp",
        _ => "image/png",
    };
    let data_uri = format!("data:{};base64,{}", mime, BASE64.encode(img_bytes));
    query_multimodal_llm(base_url, api_key, model, vision, prompt, measurements, &data_uri).await
}

enum Capability {
    Vision,
    NoVision(String),
    Unknown,
}

/// Pregunta al servidor si el modelo acepta imágenes, sin enviarlas:
/// - llama-swap: `GET /upstream/<modelo>/props` (carga el modelo si hace falta).
/// - llama.cpp `llama-server`: `GET /props` → `modalities.vision`.
///
/// Servidores que no exponen `/props` (vLLM, Ollama, APIs remotas) quedan como `Unknown` y se
/// intenta la llamada real, cuyo fallo también se reporta como error.
async fn preflight(base_url: &str, api_key: &str, model: &str, timeout_secs: u64) -> Capability {
    let root = crate::config::normalize_server_root(base_url);
    if root.is_empty() {
        return Capability::Unknown;
    }
    let Ok(client) = Client::builder().timeout(Duration::from_secs(timeout_secs.max(10))).build() else {
        return Capability::Unknown;
    };
    let candidates = [format!("{}/upstream/{}/props", root, model), format!("{}/props", root)];
    for url in candidates {
        let mut req = client.get(&url);
        if !api_key.trim().is_empty() {
            req = req.bearer_auth(api_key.trim());
        }
        let Ok(resp) = req.send().await else { continue };
        if !resp.status().is_success() {
            continue;
        }
        let Ok(props) = resp.json::<Value>().await else { continue };
        return capability_from_props(&props, &url, model);
    }
    Capability::Unknown
}

fn capability_from_props(props: &Value, url: &str, requested: &str) -> Capability {
    match props["modalities"]["vision"].as_bool() {
        Some(true) => Capability::Vision,
        Some(false) => {
            let served = props["model_alias"]
                .as_str()
                .filter(|s| !s.is_empty())
                .or_else(|| props["model_path"].as_str())
                .map(|p| {
                    let p = p.replace('\\', "/");
                    p.rsplit('/').next().unwrap_or(&p).to_string()
                })
                .unwrap_or_default();
            let served_note = if served.is_empty() || served == requested {
                String::new()
            } else {
                format!(" — se pidió `{}` pero el servidor está sirviendo `{}`", requested, served)
            };
            Capability::NoVision(format!(
                "`{}` declara `modalities.vision=false`: el modelo no tiene proyector multimodal cargado (`--mmproj`){}",
                url, served_note
            ))
        }
        None => Capability::Unknown,
    }
}

async fn query_multimodal_llm(
    base_url: &str,
    api_key: &str,
    model: &str,
    vision: &VisionConfig,
    prompt: &str,
    measurements: &str,
    data_uri: &str,
) -> Result<String, String> {
    let client = Client::builder()
        .timeout(Duration::from_secs(vision.timeout_seconds.max(10)))
        .build()
        .map_err(|e| format!("cliente HTTP: {}", e))?;

    let endpoint = format!("{}/chat/completions", base_url.trim_end_matches('/'));
    let question = format!(
        "Actúa como inspector visual de frontend.\n\
         Mediciones deterministas del navegador (son hechos; no las contradigas):\n{}\n\n\
         Instrucción sobre la imagen adjunta:\n{}",
        measurements, prompt
    );
    let payload = json!({
        "model": model,
        "messages": [{
            "role": "user",
            "content": [
                { "type": "text", "text": question },
                { "type": "image_url", "image_url": { "url": data_uri } }
            ]
        }],
        "temperature": vision.temperature,
        "max_tokens": vision.max_tokens
    });

    let mut req = client.post(&endpoint).json(&payload);
    if !api_key.trim().is_empty() {
        req = req.bearer_auth(api_key.trim());
    }
    let resp = req
        .send()
        .await
        .map_err(|e| format!("no se pudo contactar `{}` con el modelo `{}` ({})", endpoint, model, e))?;
    let status = resp.status();
    let body = resp.text().await.unwrap_or_default();
    if !status.is_success() {
        return Err(format!("el servidor devolvió HTTP {} para `{}`: {}", status, model, truncate(&body, 400)));
    }
    let parsed: Value = serde_json::from_str(&body)
        .map_err(|_| format!("respuesta no JSON del servidor: {}", truncate(&body, 300)))?;
    let msg = &parsed["choices"][0]["message"];
    let content = msg["content"]
        .as_str()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .or_else(|| msg["reasoning_content"].as_str().map(str::trim).filter(|s| !s.is_empty()));
    match content {
        Some(c) => Ok(c.to_string()),
        None => Err(format!("el modelo `{}` devolvió una respuesta vacía", model)),
    }
}

fn truncate(s: &str, max: usize) -> String {
    if s.chars().count() <= max {
        s.to_string()
    } else {
        format!("{}…", s.chars().take(max).collect::<String>())
    }
}

/// Navegador: `vision.browser_path` → `OPENED_AI_BROWSER` → rutas conocidas → `PATH`.
pub fn find_browser(configured: &str) -> Result<PathBuf, String> {
    let explicit = Some(configured.trim().to_string())
        .filter(|s| !s.is_empty())
        .or_else(|| std::env::var("OPENED_AI_BROWSER").ok().map(|s| s.trim().to_string()).filter(|s| !s.is_empty()));
    if let Some(p) = explicit {
        let path = PathBuf::from(&p);
        if path.is_file() {
            return Ok(path);
        }
        return which(&p).ok_or_else(|| {
            format!("el navegador configurado `{}` (vision.browser_path / OPENED_AI_BROWSER) no existe ni está en el PATH", p)
        });
    }

    let mut candidates: Vec<PathBuf> = Vec::new();
    if cfg!(target_os = "windows") {
        for base in ["ProgramFiles", "ProgramFiles(x86)", "LOCALAPPDATA"] {
            if let Ok(dir) = std::env::var(base) {
                let dir = PathBuf::from(dir);
                candidates.push(dir.join(r"Google\Chrome\Application\chrome.exe"));
                candidates.push(dir.join(r"Microsoft\Edge\Application\msedge.exe"));
                candidates.push(dir.join(r"Chromium\Application\chrome.exe"));
                candidates.push(dir.join(r"BraveSoftware\Brave-Browser\Application\brave.exe"));
            }
        }
    } else if cfg!(target_os = "macos") {
        for app in [
            "/Applications/Google Chrome.app/Contents/MacOS/Google Chrome",
            "/Applications/Microsoft Edge.app/Contents/MacOS/Microsoft Edge",
            "/Applications/Chromium.app/Contents/MacOS/Chromium",
            "/Applications/Brave Browser.app/Contents/MacOS/Brave Browser",
        ] {
            candidates.push(PathBuf::from(app));
        }
    }
    if let Some(p) = candidates.into_iter().find(|p| p.is_file()) {
        return Ok(p);
    }
    for name in [
        "google-chrome",
        "google-chrome-stable",
        "chromium",
        "chromium-browser",
        "microsoft-edge",
        "microsoft-edge-stable",
        "brave-browser",
        "chrome",
        "msedge",
    ] {
        if let Some(p) = which(name) {
            return Ok(p);
        }
    }
    Err("No se encontró Chrome, Edge, Chromium ni Brave. Instala uno o define `vision.browser_path` en la config (o `OPENED_AI_BROWSER`).".into())
}

fn which(name: &str) -> Option<PathBuf> {
    let path = std::env::var_os("PATH")?;
    std::env::split_paths(&path)
        .flat_map(|dir| [dir.join(name), dir.join(format!("{}.exe", name))])
        .find(|p| p.is_file())
}

/// Captura clásica (respaldo si CDP falla o `vision.emulate_viewport: false`).
async fn capture_headless_screenshot(browser: &Path, url: &str, vp: &ViewportSpec, out_png: &Path) -> Result<(), String> {
    if out_png.exists() {
        let _ = fs::remove_file(out_png);
    }
    let window_arg = format!("--window-size={},{}", vp.width, vp.height);
    let screenshot_arg = format!("--screenshot={}", out_png.display());

    let mut cmd = tokio::process::Command::new(browser);
    cmd.args(browser_flags())
        .args(["--virtual-time-budget=2500", &window_arg, &screenshot_arg, url]);
    let output = proc::run(cmd, BROWSER_TIMEOUT, 64 * 1024)
        .await
        .map_err(|e| format!("Error ejecutando {:?}: {}", browser, e))?;

    if !out_png.exists() {
        let stderr: String = output.stderr.lines().rev().take(5).collect::<Vec<_>>().join(" | ");
        return Err(format!(
            "El navegador terminó (código {:?}{}) sin generar {:?}. Detalle: {}",
            output.code,
            if output.timed_out { ", timeout" } else { "" },
            out_png,
            stderr.trim()
        ));
    }
    Ok(())
}

/// Una línea de telemetría estática del HTML local (complementa las mediciones del navegador).
fn static_telemetry(local_path: &Path) -> String {
    match fs::read_to_string(local_path) {
        Ok(html) if !html.trim().is_empty() => {
            let t = StaticStats::from_html(&html);
            format!(
                "- Estático (fuente HTML/CSS): {} @media · {} flex · {} grid · anchos fijos `width: ≥500px`: {}\n",
                t.media_queries, t.flex, t.grid, t.fixed_widths
            )
        }
        _ => String::new(),
    }
}

/// Telemetría del respaldo clásico: estática (archivo local o `--dump-dom` de una URL).
async fn legacy_dom_telemetry(browser: &Path, url: &str, local_path: &Path) -> String {
    let raw_html = if local_path.is_file() {
        fs::read_to_string(local_path).unwrap_or_default()
    } else {
        let mut cmd = tokio::process::Command::new(browser);
        cmd.args(browser_flags()).args(["--dump-dom", url]);
        proc::run(cmd, BROWSER_TIMEOUT, 2 * 1024 * 1024)
            .await
            .map(|o| o.stdout)
            .unwrap_or_default()
    };
    if raw_html.trim().is_empty() {
        return "- (No se pudo extraer el DOM: no hay mediciones; solo la captura)".to_string();
    }
    let t = StaticStats::from_html(&raw_html);
    format!(
        "- `<meta name=\"viewport\">`: {}\n- Breakpoints `@media`: {}\n- Layouts: {} Flexbox | {} Grid\n- Secciones: {} | Imágenes: {}\n- Anchos fijos `width: ≥500px` (sin contar max-/min-width): {}",
        if t.viewport_meta { "✅ Presente" } else { "❌ AUSENTE (riesgo crítico en móvil)" },
        t.media_queries,
        t.flex,
        t.grid,
        t.sections,
        t.images,
        t.fixed_widths
    )
}

struct StaticStats {
    viewport_meta: bool,
    media_queries: usize,
    flex: usize,
    grid: usize,
    sections: usize,
    images: usize,
    fixed_widths: usize,
}

impl StaticStats {
    fn from_html(raw: &str) -> Self {
        let lower = raw.to_lowercase();
        // `width:` como propiedad propia: excluye `max-width`, `min-width`, `border-width`…
        let fixed_widths = Regex::new(r"(?i)(?:^|[^-\w])width\s*:\s*(?:[5-9]\d{2}|\d{4,})px")
            .map(|re| re.find_iter(raw).count())
            .unwrap_or(0);
        Self {
            viewport_meta: lower.contains("name=\"viewport\"") || lower.contains("name='viewport'"),
            media_queries: lower.matches("@media").count(),
            flex: lower.matches("display: flex").count() + lower.matches("display:flex").count(),
            grid: lower.matches("display: grid").count() + lower.matches("display:grid").count(),
            sections: lower.matches("<section").count(),
            images: lower.matches("<img").count(),
            fixed_widths,
        }
    }
}

fn resolve_local_path(workspace: &Path, raw: &str) -> PathBuf {
    let p = PathBuf::from(raw);
    if p.is_absolute() {
        p
    } else {
        workspace.join(p)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fixed_width_regex_ignores_max_and_min_width() {
        let css = ".a{max-width:1200px} .b{min-width: 600px} .c{border-width:900px} .d{width: 800px} .e{\nwidth:1440px}";
        assert_eq!(StaticStats::from_html(css).fixed_widths, 2);
    }

    #[test]
    fn props_without_vision_explain_mmproj_and_served_model() {
        let props = json!({ "modalities": { "vision": false }, "model_path": "C:\\m\\Qwen3.5-4B-Q4_K_M.gguf" });
        match capability_from_props(&props, "http://h/props", "qwen36-uncensored") {
            Capability::NoVision(r) => {
                assert!(r.contains("--mmproj"), "{}", r);
                assert!(r.contains("se pidió `qwen36-uncensored`"), "{}", r);
                assert!(r.contains("`Qwen3.5-4B-Q4_K_M.gguf`"), "{}", r);
            }
            _ => panic!("debió detectar ausencia de visión"),
        }
        assert!(matches!(capability_from_props(&json!({ "modalities": { "vision": true } }), "u", "m"), Capability::Vision));
        assert!(matches!(capability_from_props(&json!({}), "u", "m"), Capability::Unknown));
    }

    #[test]
    fn missing_verdict_is_an_error_unless_configured_otherwise() {
        let err: Result<String, String> = Err("sin mmproj".to_string());
        let strict = compose_report("h", "📏 mediciones", "m", err.clone(), true);
        assert!(strict.starts_with("[ERROR vision_inspect: SIN ANÁLISIS VISUAL]"), "{}", strict);
        assert!(strict.contains("📏 mediciones"));
        let lenient = compose_report("h", "📏 mediciones", "m", err, false);
        assert!(lenient.starts_with("ℹ️"), "{}", lenient);
        assert!(lenient.contains("NO fue analizada"));
        let ok = compose_report("h", "📏", "m", Ok("todo bien".into()), true);
        assert!(ok.contains("SÍ fue analizada") && ok.contains("todo bien"));
    }

    #[test]
    fn vision_model_resolution_order() {
        let mut v = VisionConfig::default();
        assert_eq!(resolve_vision_model(&json!({}), &v, Some("agente")), "agente");
        v.model = "vl".into();
        assert_eq!(resolve_vision_model(&json!({}), &v, Some("agente")), "vl");
        assert_eq!(resolve_vision_model(&json!({ "vision_model": "x" }), &v, None), "x");
        assert_eq!(resolve_vision_model(&json!({}), &VisionConfig::default(), None), "");
    }

    #[tokio::test]
    async fn unreachable_vision_server_is_reported_as_error() {
        let server = ServerConfig { base_url: "http://127.0.0.1:9/v1".into(), ..ServerConfig::default() };
        let vision = VisionConfig { timeout_seconds: 10, ..VisionConfig::default() };
        let r = visual_verdict(&server, &vision, "m", "p", "", Path::new("x.png"), b"png").await;
        assert!(r.is_err());
    }
}
