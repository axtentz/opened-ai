//! Cliente CDP mínimo (Chrome DevTools Protocol) sin dependencias extra.
//!
//! Lanza Chrome/Edge/Chromium headless con `--remote-debugging-port=0` y un perfil temporal,
//! se conecta por WebSocket (RFC 6455, solo `ws://` en loopback), emula el viewport real
//! (`Emulation.setDeviceMetricsOverride`, sin el ancho mínimo de ~500 px de `--window-size`),
//! mide el DOM renderizado con JavaScript determinista y captura la pantalla.
//!
//! Las mediciones no dependen de ningún modelo: son la fuente de verdad de `vision_inspect`.

use crate::config::ViewportSpec;
use crate::tools::proc;
use crate::tools::web_fetch::{self, Fetched, Fetcher};
use base64::engine::general_purpose::STANDARD as BASE64;
use base64::Engine;
use serde_json::{json, Value};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::TcpStream;

const MAX_WS_MESSAGE: usize = 64 * 1024 * 1024;
const MAX_EVENTS: usize = 400;
const LOAD_TIMEOUT: Duration = Duration::from_secs(20);
const PORT_TIMEOUT: Duration = Duration::from_secs(20);

pub struct PageReport {
    pub screenshot_png: Vec<u8>,
    /// Resultado de [`MEASURE_JS`] (o `{"error": ...}` si la evaluación falló).
    pub metrics: Value,
    pub console_errors: Vec<String>,
    /// Avisos no fatales (p. ej. la página no disparó `load`).
    pub notes: Vec<String>,
}

/// Navegador lanzado para una sesión, con su perfil temporal.
struct Launched {
    child: tokio::process::Child,
    profile: PathBuf,
    port_rx: tokio::sync::oneshot::Receiver<u16>,
}

impl Launched {
    fn start(browser: &Path, base_flags: &[&str]) -> Result<Self, String> {
        let profile = std::env::temp_dir().join(format!("oai-cdp-{}-{}", std::process::id(), seed() % 1_000_000_007));
        std::fs::create_dir_all(&profile).map_err(|e| format!("no se pudo crear el perfil temporal {:?}: {}", profile, e))?;

        let mut cmd = tokio::process::Command::new(browser);
        cmd.args(base_flags)
            .arg("--remote-debugging-port=0")
            .arg(format!("--user-data-dir={}", profile.display()))
            .args(["--no-default-browser-check", "--disable-background-networking", "--mute-audio", "about:blank"])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .kill_on_drop(true);
        proc::isolate_process_group(&mut cmd);
        let mut child = cmd.spawn().map_err(|e| format!("no se pudo lanzar {:?}: {}", browser, e))?;

        // Chromium anuncia "DevTools listening on ws://127.0.0.1:PUERTO/..." por stderr. Se lee en una
        // tarea aparte (drenando el pipe para que nunca se bloquee) y, como respaldo, se mira el archivo
        // `DevToolsActivePort` del perfil (no visible si el navegador corre confinado, p. ej. snap).
        let (port_tx, port_rx) = tokio::sync::oneshot::channel::<u16>();
        if let Some(stderr) = child.stderr.take() {
            tokio::spawn(async move {
                let mut lines = BufReader::new(stderr).lines();
                let mut tx = Some(port_tx);
                while let Ok(Some(line)) = lines.next_line().await {
                    if let Some(port) = port_from_devtools_line(&line) {
                        if let Some(t) = tx.take() {
                            let _ = t.send(port);
                        }
                    }
                }
            });
        }
        Ok(Self { child, profile, port_rx })
    }

    async fn connect(&mut self) -> Result<Cdp, String> {
        let port = wait_devtools_port(&self.profile, &mut self.port_rx).await?;
        let ws_url = page_ws_url(port).await?;
        let mut cdp = Cdp { ws: WsClient::connect(&ws_url).await?, next_id: 0, events: Vec::new() };
        for domain in ["Page.enable", "Runtime.enable", "Log.enable"] {
            cdp.call(domain, json!({})).await?;
        }
        Ok(cdp)
    }

    async fn close(mut self) {
        if let Some(p) = self.child.id() {
            proc::kill_tree(p);
        }
        let _ = self.child.kill().await;
        remove_profile(&self.profile).await;
    }
}

/// Abre `url` en el navegador con el viewport emulado, mide el DOM y captura la pantalla.
pub async fn inspect_page(
    browser: &Path,
    base_flags: &[&str],
    url: &str,
    vp: &ViewportSpec,
    settle_ms: u64,
    full_page: bool,
    timeout: Duration,
) -> Result<PageReport, String> {
    let mut b = Launched::start(browser, base_flags)?;
    let result = match tokio::time::timeout(timeout, session(&mut b, url, vp, settle_ms, full_page)).await {
        Ok(r) => r,
        Err(_) => Err(format!("timeout de {} s inspeccionando la página", timeout.as_secs())),
    };
    b.close().await;
    result
}

/// Sin red propia: lo que no conteste `oai` (WebSocket, WebRTC, workers…) muere en un proxy que no existe.
const OFFLINE_FLAGS: &[&str] = &[
    "--proxy-server=http://127.0.0.1:1",
    "--proxy-bypass-list=<-loopback>",
    "--host-resolver-rules=MAP * ~NOTFOUND",
    "--force-webrtc-ip-handling-policy=disable_non_proxied_udp",
];
const RENDER_TIMEOUT: Duration = Duration::from_secs(30);
/// A partir de aquí se entrega lo que haya.
const RENDER_ENOUGH: Duration = Duration::from_secs(15);
const MAX_REQUESTS: usize = 200;
const MAX_RESOURCE_BYTES: usize = 8 * 1024 * 1024;
const MAX_PAGE_BYTES: usize = 25 * 1024 * 1024;

const TEXT_LENGTH_JS: &str = "document.body ? document.body.innerText.trim().length : 0";
/// HTML final sin lo que no es texto. El contenido de los componentes web no sale en `outerHTML`: se añade.
const FINAL_HTML_JS: &str = r#"(() => {
  const flat = (root) => root.querySelectorAll('*').forEach((e) => {
    if (!e.shadowRoot) return;
    flat(e.shadowRoot);
    try { const d = document.createElement('div'); d.innerHTML = e.shadowRoot.innerHTML; e.prepend(d); } catch (_) {}
  });
  flat(document);
  document.querySelectorAll('script,style,svg,noscript,template,link').forEach((e) => e.remove());
  return { url: location.href, html: document.documentElement.outerHTML.slice(0, 3000000) };
})()"#;

/// Abre una página ya descargada, ejecuta su JavaScript y devuelve su dirección y su HTML final.
pub async fn render_page(browser: &Path, base_flags: &[&str], page: Fetched, net: Fetcher) -> Result<(String, String), String> {
    let flags: Vec<&str> = base_flags.iter().chain(OFFLINE_FLAGS).copied().collect();
    let mut b = Launched::start(browser, &flags)?;
    let result = match tokio::time::timeout(RENDER_TIMEOUT, rendered(&mut b, page, std::sync::Arc::new(net))).await {
        Ok(r) => r,
        Err(_) => Err(format!("no terminó en {} s", RENDER_TIMEOUT.as_secs())),
    };
    b.close().await;
    result
}

async fn rendered(b: &mut Launched, page: Fetched, net: std::sync::Arc<Fetcher>) -> Result<(String, String), String> {
    let mut cdp = b.connect().await?;
    cdp.call("Fetch.enable", json!({ "patterns": [{ "urlPattern": "*" }] })).await?;
    let _ = cdp.call("Browser.setDownloadBehavior", json!({ "behavior": "deny" })).await;
    cdp.events.clear();
    let origin = page.url.origin().ascii_serialization();
    cdp.send("Page.navigate", json!({ "url": page.url.as_str() })).await?;
    let (mut first, mut main_frame) = (Some(page), Value::Null);
    let mut jobs = tokio::task::JoinSet::new();
    let (mut requests, mut bytes, mut loaded, mut length) = (0, 0, false, 0);
    let (start, mut changed) = (Instant::now(), Instant::now());
    let mut tick = tokio::time::interval(Duration::from_millis(250));
    // Consultas a la página: no se espera su respuesta, porque ella puede estar esperando una descarga
    let (mut measuring, mut finishing) = (None, None);
    loop {
        for ev in std::mem::take(&mut cdp.events) {
            let p = &ev["params"];
            match ev["method"].as_str().unwrap_or("") {
                "Page.loadEventFired" => loaded = true,
                "Page.javascriptDialogOpening" => cdp.send("Page.handleJavaScriptDialog", json!({ "accept": false })).await?,
                "Fetch.requestPaused" => {
                    let id = p["requestId"].clone();
                    if main_frame.is_null() {
                        main_frame = p["frameId"].clone();
                    }
                    match answer_for(p, p["frameId"] == main_frame) {
                        // La página ya está descargada: no se pide dos veces
                        Answer::Fetch if first.is_some() => cdp.fulfill(id, first.take().unwrap()).await?,
                        Answer::Fetch if requests < MAX_REQUESTS && bytes < MAX_PAGE_BYTES => {
                            requests += 1;
                            let (net, req, origin) = (net.clone(), p["request"].clone(), origin.clone());
                            jobs.spawn(async move { (id, fetch_for_page(&net, &req, &origin).await) });
                        }
                        Answer::Empty => {
                            let body = json!({ "requestId": id, "responseCode": 200, "responseHeaders": [{ "name": "content-type", "value": "text/css" }] });
                            cdp.send("Fetch.fulfillRequest", body).await?
                        }
                        _ => cdp.refuse(id).await?,
                    }
                }
                _ => {}
            }
        }
        tokio::select! {
            raw = cdp.ws.recv_text() => {
                let msg: Value = serde_json::from_str(&raw?).map_err(|e| format!("JSON CDP inválido: {}", e))?;
                let id = msg["id"].as_u64();
                let value = &msg["result"]["result"]["value"];
                if id.is_some() && id == finishing {
                    return Ok((value["url"].as_str().unwrap_or("").to_string(), value["html"].as_str().ok_or("no entregó su contenido")?.to_string()));
                }
                if id.is_some() && id == measuring {
                    measuring = None;
                    let now = value.as_u64().unwrap_or(0);
                    if now != length {
                        (length, changed) = (now, Instant::now());
                    }
                }
                cdp.push_event(msg);
            }
            Some(Ok((id, got))) = jobs.join_next(), if !jobs.is_empty() => match got {
                Ok(f) => {
                    bytes += f.body.len();
                    cdp.fulfill(id, f).await?;
                }
                Err(_) => cdp.refuse(id).await?,
            },
            _ = tick.tick(), if finishing.is_none() => {
                // Con peticiones en marcha se espera más: pueden traer el texto, o no acabar nunca
                let patience = match (jobs.is_empty(), length) {
                    (_, 0) => 5000,
                    (true, _) => 700,
                    (false, _) => 4000,
                };
                if loaded && changed.elapsed() >= Duration::from_millis(patience) || start.elapsed() > RENDER_ENOUGH {
                    cdp.send("Runtime.evaluate", json!({ "expression": FINAL_HTML_JS, "returnByValue": true })).await?;
                    finishing = Some(cdp.next_id);
                } else if measuring.is_none() {
                    cdp.send("Runtime.evaluate", json!({ "expression": TEXT_LENGTH_JS, "returnByValue": true })).await?;
                    measuring = Some(cdp.next_id);
                }
            }
        }
    }
}

enum Answer {
    Fetch,
    Empty,
    Refuse,
}

/// Solo se descarga lo que puede traer texto. Nada que escriba en el servidor, salvo las consultas POST.
fn answer_for(paused: &Value, in_main_frame: bool) -> Answer {
    let method = paused["request"]["method"].as_str().unwrap_or("");
    match (paused["resourceType"].as_str().unwrap_or(""), method) {
        ("Document", "GET") if in_main_frame => Answer::Fetch,
        ("Script", "GET") | ("XHR" | "Fetch", "GET" | "HEAD" | "POST") | (_, "OPTIONS") => Answer::Fetch,
        // Hay aplicaciones que no arrancan hasta que carga su hoja de estilo
        ("Stylesheet", _) => Answer::Empty,
        _ => Answer::Refuse,
    }
}

async fn fetch_for_page(net: &Fetcher, req: &Value, origin: &str) -> Result<Fetched, String> {
    use reqwest::header::{HeaderMap, HeaderName, HeaderValue, ORIGIN};
    let mut headers = HeaderMap::new();
    for (k, v) in req["headers"].as_object().into_iter().flatten() {
        let k = k.to_lowercase();
        let ours = matches!(k.as_str(), "host" | "content-length" | "connection" | "accept-encoding" | "cookie" | "user-agent") || k.starts_with("sec-");
        if let (false, Ok(name), Ok(value)) = (ours, HeaderName::from_bytes(k.as_bytes()), HeaderValue::from_str(v.as_str().unwrap_or(""))) {
            headers.insert(name, value);
        }
    }
    let url = req["url"].as_str().unwrap_or("");
    if !url.starts_with(&format!("{}/", origin)) && !headers.contains_key(ORIGIN) {
        headers.extend(HeaderValue::from_str(origin).ok().map(|v| (ORIGIN, v)));
    }
    let body = match req["postDataEntries"].as_array() {
        Some(parts) => Some(parts.iter().filter_map(|p| BASE64.decode(p["bytes"].as_str()?).ok()).flatten().collect()),
        None => req["postData"].as_str().map(|s| s.as_bytes().to_vec()),
    };
    let method = req["method"].as_str().unwrap_or("GET").parse().map_err(|_| "método inválido".to_string())?;
    let f = web_fetch::read_body(net.open(method, url, headers, body).await?, MAX_RESOURCE_BYTES).await?;
    if f.truncated {
        return Err("archivo demasiado grande".into());
    }
    Ok(f)
}

/// Resultado de abrir y usar una página sin ningún modelo de por medio.
#[derive(Default)]
pub struct UseReport {
    pub broken: Vec<String>,
    /// Botones que no producen ningún efecto observable.
    pub inert: Vec<String>,
    /// Peticiones a otros servidores que fallaron: puede ser un servicio apagado, no un error de la página.
    pub external: Vec<String>,
    pub buttons: usize,
}

/// Abre la página en escritorio y móvil, la mide y pulsa sus botones.
pub async fn check_page(browser: &Path, base_flags: &[&str], url: &str, settle_ms: u64, timeout: Duration) -> Result<UseReport, String> {
    let mut b = Launched::start(browser, base_flags)?;
    let result = match tokio::time::timeout(timeout, use_page(&mut b, url, settle_ms)).await {
        Ok(r) => r,
        Err(_) => Err(format!("la comprobación no acabó en {} s", timeout.as_secs())),
    };
    b.close().await;
    result
}

async fn use_page(b: &mut Launched, url: &str, settle_ms: u64) -> Result<UseReport, String> {
    let mut cdp = b.connect().await?;
    let mut out = UseReport::default();
    let mut errors: Vec<String> = Vec::new();
    for (label, w, h, mobile) in [("móvil (390 px)", 390, 844, true), ("escritorio (1440 px)", 1440, 900, false)] {
        cdp.open(url, w, h, mobile, settle_ms).await?;
        let m = cdp.eval(MEASURE_JS).await?;
        if is_blank(&m) {
            out.broken.push(format!("PÁGINA EN BLANCO en {}: no se ve ningún texto ni imagen (revisa qué oculta el contenido, p. ej. `display: none` en html o body)", label));
        }
        let (cw, sw) = (m["client_width"].as_f64().unwrap_or(0.0), m["scroll_width"].as_f64().unwrap_or(0.0));
        if sw > cw + 1.0 {
            let who: Vec<&str> = m["overflowing"]["examples"].as_array().into_iter().flatten().filter_map(|x| x.as_str()).take(3).collect();
            out.broken.push(format!("en {} el contenido se sale: {} px en {} px. {}", label, sw, cw, who.join("; ")));
        }
        if !mobile {
            let list = |k: &str| m[k].as_array().into_iter().flatten().filter_map(|x| x.as_str()).collect::<Vec<_>>().join(", ");
            for (k, what) in [("broken_anchors", "enlaces internos a un destino que no existe"), ("broken_images", "imágenes que no cargan")] {
                if !list(k).is_empty() {
                    out.broken.push(format!("{}: {}", what, list(k)));
                }
            }
        }
        for e in console_errors(&cdp.events) {
            if !errors.contains(&e) {
                errors.push(e);
            }
        }
    }
    // Todos seguidos; los que no reaccionan se repiten uno a uno en la página recién cargada, con más
    // tiempo: el efecto puede tardar o depender de lo que hizo el botón anterior.
    let mut suspects: Vec<u64> = Vec::new();
    let mut todo = "null".to_string();
    // Un filtro o una pestaña esconde botones que aún no se han pulsado: van en otra vuelta
    for round in 0..4 {
        if round > 0 {
            cdp.open(url, 1440, 900, false, settle_ms.min(600)).await?;
        }
        cdp.events.clear();
        let r = cdp.eval(&press_js(&todo, 150)).await?;
        out.buttons += r["pressed"].as_u64().unwrap_or(0) as usize;
        suspects.extend(r["inert"].as_array().into_iter().flatten().filter_map(|v| v["i"].as_u64()));
        for e in console_errors(&cdp.events) {
            if !errors.iter().any(|x| x.starts_with(&e)) {
                errors.push(format!("{} (al pulsar los botones)", e));
            }
        }
        if r["pressed"] == 0 || r["left"].as_array().is_none_or(|l| l.is_empty()) {
            break;
        }
        todo = r["left"].to_string();
    }
    for i in suspects.into_iter().take(8) {
        cdp.open(url, 1440, 900, false, settle_ms.min(600)).await?;
        let again = cdp.eval(&press_js(&format!("[{}]", i), 700)).await?;
        if let Some(name) = again["inert"][0]["name"].as_str() {
            out.inert.push(format!("«{}»", name));
        }
    }
    let own = url.split('/').take(3).collect::<Vec<_>>().join("/");
    let (external, own_errors): (Vec<String>, Vec<String>) = errors.into_iter().partition(|e| e.starts_with("network: ") && !e.contains(&own));
    out.external = external;
    out.broken.extend(own_errors.into_iter().map(|e| format!("error en la consola: {}", e)));
    Ok(out)
}

fn is_blank(m: &Value) -> bool {
    m["error"].is_null() && m["text_elements"].as_u64() == Some(0) && m["visible_media"].as_u64() == Some(0)
}

/// Pulsa los botones visibles (todos, o los índices de la lista `only`). Devuelve los que no cambian nada
/// (`inert`) y los que quedaron escondidos antes de llegar a ellos (`left`).
fn press_js(only: &str, wait_ms: u64) -> String {
    PRESS_JS.replace("__ONLY__", only).replace("__WAIT__", &wait_ms.to_string())
}

const PRESS_JS: &str = r##"(async () => {
  const only = __ONLY__, wait = (ms) => new Promise((r) => setTimeout(r, ms));
  let hit = false;
  for (const k of ['alert', 'confirm', 'prompt', 'open', 'print']) window[k] = () => { hit = true; return k === 'confirm' ? false : null; };
  // Pulsar «Borrar» o «Enviar» no debe cambiar datos de verdad: solo salen las lecturas
  const reads = (m) => /^(GET|HEAD)$/i.test(m || 'GET');
  const realFetch = window.fetch;
  window.fetch = (u, o) => { hit = true; return reads((o && o.method) || (u && u.method)) ? realFetch.call(window, u, o) : Promise.resolve(new Response('{}', { status: 200 })); };
  const X = XMLHttpRequest.prototype, xOpen = X.open, xSend = X.send;
  X.open = function (m, ...r) { this.__reads = reads(m); return xOpen.call(this, m, ...r); };
  X.send = function (d) { hit = true; if (this.__reads) return xSend.call(this, d); };
  navigator.sendBeacon = () => { hit = true; return true; };
  HTMLFormElement.prototype.submit = function () { hit = true; };
  try { navigator.clipboard.writeText = async () => { hit = true; }; } catch (e) {}
  try { const p = HTMLMediaElement.prototype.play; HTMLMediaElement.prototype.play = function () { hit = true; return p.call(this); }; } catch (e) {}
  window.addEventListener('submit', (e) => { hit = true; e.preventDefault(); });
  window.addEventListener('hashchange', () => { hit = true; });
  const state = () => {
    let s = document.documentElement.outerHTML.replace(/<script[\s\S]*?<\/script>/g, '') + scrollX + ',' + scrollY + document.title + localStorage.length;
    for (const x of document.querySelectorAll('input,select,textarea')) s += '|' + x.value + x.checked;
    for (const x of Array.from(document.querySelectorAll('canvas')).slice(0, 3)) try { s += x.toDataURL(); } catch (e) {}
    return s;
  };
  const chosen = (b) => ['aria-pressed', 'aria-selected', 'aria-current'].some((a) => { const v = b.getAttribute(a); return v && v !== 'false'; })
    || /(^|[\s_-])(is-)?(active|activo|activa|selected|current)(\s|$)/i.test(typeof b.className === 'string' ? b.className : '');
  const all = Array.from(document.querySelectorAll('button, [role="button"], input[type="button"]'));
  const inert = [], left = []; let pressed = 0;
  const shown = all.map((b) => b.getClientRects().length > 0);
  for (let i = 0; i < all.length && pressed < 40; i++) {
    const b = all[i];
    if (!shown[i] || (only && !only.includes(i))) continue;
    if (!b.isConnected || !b.getClientRects().length) { left.push(i); continue; }
    if (b.disabled || chosen(b)) continue;
    hit = false; pressed++;
    const before = state();
    b.click();
    await wait(__WAIT__);
    if (!hit && state() === before) inert.push({ i, name: (b.innerText || b.value || b.getAttribute('aria-label') || b.id || b.className || 'sin texto').trim().replace(/\s+/g, ' ').slice(0, 40) });
  }
  return { pressed, inert, left };
})()"##;

async fn session(
    browser: &mut Launched,
    url: &str,
    vp: &ViewportSpec,
    settle_ms: u64,
    full_page: bool,
) -> Result<PageReport, String> {
    let mut cdp = browser.connect().await?;
    let mut notes = Vec::new();

    cdp.call(
        "Emulation.setDeviceMetricsOverride",
        json!({ "width": vp.width, "height": vp.height, "deviceScaleFactor": vp.scale, "mobile": vp.mobile }),
    )
    .await?;
    if vp.mobile {
        let _ = cdp
            .call("Emulation.setTouchEmulationEnabled", json!({ "enabled": true, "maxTouchPoints": 5 }))
            .await;
    }

    cdp.events.clear();
    let nav = cdp.call("Page.navigate", json!({ "url": url })).await?;
    if let Some(err) = nav.get("errorText").and_then(|v| v.as_str()).filter(|s| !s.is_empty()) {
        return Err(format!("el navegador no pudo cargar {}: {}", url, err));
    }
    if !cdp.wait_event("Page.loadEventFired", LOAD_TIMEOUT).await {
        notes.push(format!("la página no disparó `load` en {} s; se midió igualmente", LOAD_TIMEOUT.as_secs()));
    }
    tokio::time::sleep(Duration::from_millis(settle_ms)).await;

    let eval = cdp
        .call("Runtime.evaluate", json!({ "expression": MEASURE_JS, "returnByValue": true }))
        .await?;
    let metrics = if let Some(ex) = eval.get("exceptionDetails") {
        json!({ "error": ex["exception"]["description"].as_str().or(ex["text"].as_str()).unwrap_or("excepción al medir") })
    } else {
        eval["result"]["value"].clone()
    };

    // Captura en píxeles CSS (scale = 1/dpr): imagen más pequeña y legible para modelos de visión.
    let height = if full_page {
        metrics["scroll_height"].as_f64().unwrap_or(vp.height as f64).clamp(vp.height as f64, 10_000.0)
    } else {
        vp.height as f64
    };
    let shot = cdp
        .call(
            "Page.captureScreenshot",
            json!({
                "format": "png",
                "fromSurface": true,
                "captureBeyondViewport": full_page,
                "clip": { "x": 0, "y": 0, "width": vp.width, "height": height, "scale": 1.0 / vp.scale }
            }),
        )
        .await?;
    let png = BASE64
        .decode(shot["data"].as_str().unwrap_or(""))
        .map_err(|e| format!("captura CDP inválida: {}", e))?;
    if png.is_empty() {
        return Err("el navegador devolvió una captura vacía".into());
    }

    Ok(PageReport { screenshot_png: png, metrics, console_errors: console_errors(&cdp.events), notes })
}

fn port_from_devtools_line(line: &str) -> Option<u16> {
    let rest = line.split("DevTools listening on ws://").nth(1)?;
    let hostport = rest.split('/').next()?;
    hostport.rsplit(':').next()?.trim().parse().ok()
}

async fn wait_devtools_port(profile: &Path, rx: &mut tokio::sync::oneshot::Receiver<u16>) -> Result<u16, String> {
    let file = profile.join("DevToolsActivePort");
    let deadline = Instant::now() + PORT_TIMEOUT;
    while Instant::now() < deadline {
        if let Ok(p) = rx.try_recv() {
            return Ok(p);
        }
        if let Ok(raw) = std::fs::read_to_string(&file) {
            if let Some(p) = raw.lines().next().and_then(|l| l.trim().parse::<u16>().ok()) {
                return Ok(p);
            }
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    Err("el navegador no abrió el puerto de depuración remota (¿se cerró al arrancar?)".into())
}

async fn page_ws_url(port: u16) -> Result<String, String> {
    let client = reqwest::Client::builder()
        .no_proxy()
        .timeout(Duration::from_secs(5))
        .build()
        .map_err(|e| e.to_string())?;
    let url = format!("http://127.0.0.1:{}/json/list", port);
    for _ in 0..20 {
        if let Ok(resp) = client.get(&url).send().await {
            if let Ok(list) = resp.json::<Value>().await {
                let page = list.as_array().and_then(|a| {
                    a.iter()
                        .find(|t| t["type"] == "page")
                        .and_then(|t| t["webSocketDebuggerUrl"].as_str())
                        .map(String::from)
                });
                if let Some(ws) = page {
                    return Ok(ws);
                }
            }
        }
        tokio::time::sleep(Duration::from_millis(150)).await;
    }
    Err(format!("no se encontró una pestaña depurable en {}", url))
}

async fn remove_profile(profile: &PathBuf) {
    // En Windows el navegador puede tardar en soltar los archivos del perfil.
    for _ in 0..10 {
        if std::fs::remove_dir_all(profile).is_ok() || !profile.exists() {
            return;
        }
        tokio::time::sleep(Duration::from_millis(300)).await;
    }
}

fn console_errors(events: &[Value]) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for e in events {
        let p = &e["params"];
        let line = match e["method"].as_str().unwrap_or("") {
            "Runtime.consoleAPICalled" if matches!(p["type"].as_str(), Some("error") | Some("assert")) => {
                let args: Vec<String> = p["args"]
                    .as_array()
                    .map(|a| {
                        a.iter()
                            .map(|x| {
                                x["value"]
                                    .as_str()
                                    .or(x["description"].as_str())
                                    .map(String::from)
                                    .unwrap_or_else(|| x["value"].to_string())
                            })
                            .collect()
                    })
                    .unwrap_or_default();
                Some(format!("console.error: {}", args.join(" ")))
            }
            "Runtime.exceptionThrown" => {
                let d = &p["exceptionDetails"];
                Some(format!(
                    "excepción JS: {}",
                    d["exception"]["description"].as_str().or(d["text"].as_str()).unwrap_or("?")
                ))
            }
            "Log.entryAdded" if p["entry"]["level"] == "error" => {
                let entry = &p["entry"];
                let src = entry["url"].as_str().filter(|u| !u.is_empty()).map(|u| format!(" ({})", u)).unwrap_or_default();
                Some(format!("{}: {}{}", entry["source"].as_str().unwrap_or("log"), entry["text"].as_str().unwrap_or(""), src))
            }
            _ => None,
        };
        if let Some(l) = line {
            let l: String = l.replace('\n', " ").chars().take(220).collect();
            if !out.contains(&l) {
                out.push(l);
            }
        }
        if out.len() >= 8 {
            break;
        }
    }
    out
}

/// Convierte las mediciones en texto compacto para el modelo (pensado para contextos de 8-16K).
pub fn format_measurements(m: &Value, vp_label: &str, vp: &ViewportSpec, console: &[String], notes: &[String]) -> String {
    let mut out = format!(
        "📏 [MEDICIONES DEL NAVEGADOR — deterministas, viewport {} emulado {}x{} @{}x{}]:\n",
        vp_label,
        vp.width,
        vp.height,
        vp.scale,
        if vp.mobile { " móvil" } else { "" }
    );
    if let Some(err) = m.get("error").and_then(|v| v.as_str()) {
        out.push_str(&format!("- ❌ No se pudo medir el DOM: {}\n", err));
        return out;
    }
    let n = |v: &Value| v.as_f64().unwrap_or(0.0);
    let examples = |v: &Value| -> String {
        v["examples"]
            .as_array()
            .map(|a| a.iter().filter_map(|x| x.as_str()).map(|s| format!("\n    · {}", s)).collect())
            .unwrap_or_default()
    };

    if is_blank(m) {
        out.push_str("- Contenido visible: ❌ PÁGINA EN BLANCO, no se ve ningún texto ni imagen. Lo demás no se puede dar por bueno: arregla primero lo que oculta el contenido.\n");
    }
    let cw = n(&m["client_width"]);
    let sw = n(&m["scroll_width"]);
    let overflow_count = n(&m["overflowing"]["count"]);
    let hidden_x = m["overflow_x"]["html"] != "visible" || m["overflow_x"]["body"] != "visible";
    if vp.mobile && cw > vp.width as f64 + 1.0 {
        // En móvil el layout viewport se ensancha (980px sin meta viewport, o por contenido ancho)
        // y el navegador ESCALA toda la página: no hay barra, pero todo se ve diminuto.
        out.push_str(&format!(
            "- Ancho de maquetación: ❌ la página se maqueta a {}px en un móvil de {}px y el navegador la reduce \
             (falta `<meta name=\"viewport\" content=\"width=device-width\">` o hay contenido que la ensancha)\n",
            cw, vp.width
        ));
    }
    if sw > cw + 1.0 {
        out.push_str(&format!(
            "- Scroll horizontal: ❌ SÍ — el documento mide {}px en un viewport de {}px\n",
            sw, cw
        ));
    } else if overflow_count > 0.0 && hidden_x {
        out.push_str(&format!(
            "- Scroll horizontal: ⚠️ no hay barra, pero `overflow-x` está oculto en html/body y {} elemento(s) quedan RECORTADOS\n",
            overflow_count
        ));
    } else {
        out.push_str(&format!("- Scroll horizontal: ✅ no (documento {}px = viewport {}px)\n", sw, cw));
    }
    if overflow_count > 0.0 {
        out.push_str(&format!(
            "- Elementos que se salen del viewport: {}{}\n",
            overflow_count,
            examples(&m["overflowing"])
        ));
    }

    let low = n(&m["low_contrast"]["count"]);
    let texts = n(&m["text_elements"]);
    let unknown = n(&m["contrast_unknown"]);
    let unknown_note = if unknown > 0.0 {
        format!(" ({} sin fondo medible: imagen/gradiente/color moderno)", unknown)
    } else {
        String::new()
    };
    if low > 0.0 {
        out.push_str(&format!(
            "- Contraste WCAG AA: ❌ {} de {} textos fallan{}{}\n",
            low,
            texts,
            unknown_note,
            examples(&m["low_contrast"])
        ));
    } else if texts == 0.0 {
        out.push_str("- Contraste WCAG AA: sin medir (no hay textos visibles)\n");
    } else {
        out.push_str(&format!("- Contraste WCAG AA: ✅ {} textos medidos, 0 fallos{}\n", texts, unknown_note));
    }
    if let Some(min) = m["min_contrast"].as_str().filter(|s| !s.is_empty()) {
        out.push_str(&format!("  (peor contraste medido: {})\n", min));
    }

    let hidden = n(&m["hidden_text"]["count"]);
    if hidden > 0.0 {
        out.push_str(&format!(
            "- Texto invisible (opacity≈0): {} — p. ej. animaciones de aparición que aún no se dispararon{}\n",
            hidden,
            examples(&m["hidden_text"])
        ));
    }
    let small = n(&m["small_text"]["count"]);
    if small > 0.0 {
        out.push_str(&format!("- Texto menor a 12px: {}{}\n", small, examples(&m["small_text"])));
    }
    let targets = n(&m["small_targets"]["count"]);
    if vp.mobile && targets > 0.0 {
        out.push_str(&format!(
            "- Objetivos táctiles menores a 24x24px: {}{}\n",
            targets,
            examples(&m["small_targets"])
        ));
    }
    let anchors: Vec<&str> = m["broken_anchors"].as_array().map(|a| a.iter().filter_map(|x| x.as_str()).collect()).unwrap_or_default();
    out.push_str(&if anchors.is_empty() {
        "- Anclas internas (#id): ✅ todas existen\n".to_string()
    } else {
        format!("- Anclas internas rotas: ❌ {}\n", anchors.join(", "))
    });
    let broken_imgs: Vec<&str> = m["broken_images"].as_array().map(|a| a.iter().filter_map(|x| x.as_str()).collect()).unwrap_or_default();
    if !broken_imgs.is_empty() {
        out.push_str(&format!("- Imágenes rotas: ❌ {}\n", broken_imgs.join(", ")));
    }
    let no_alt = n(&m["images_without_alt"]);
    if no_alt > 0.0 {
        out.push_str(&format!("- Imágenes sin `alt`: {}\n", no_alt));
    }
    if console.is_empty() {
        out.push_str("- Errores de consola/red: ✅ ninguno\n");
    } else {
        out.push_str(&format!(
            "- Errores de consola/red: ❌ {}{}\n",
            console.len(),
            console.iter().map(|c| format!("\n    · {}", c)).collect::<String>()
        ));
    }
    out.push_str(&format!(
        "- `<meta name=\"viewport\">`: {} · `lang`: {} · título: {}\n",
        if m["has_viewport_meta"] == true { "✅" } else { "❌ ausente" },
        m["lang"].as_str().filter(|s| !s.is_empty()).unwrap_or("❌ ausente"),
        m["title"].as_str().filter(|s| !s.is_empty()).unwrap_or("❌ vacío")
    ));
    for note in notes {
        out.push_str(&format!("- ⚠️ {}\n", note));
    }
    out
}

/// Mediciones deterministas sobre el DOM renderizado. Devuelve un objeto JSON plano.
const MEASURE_JS: &str = r##"(() => {
  const de = document.documentElement, body = document.body;
  const vw = de.clientWidth;
  const sw = Math.max(de.scrollWidth, body ? body.scrollWidth : 0);
  const desc = (el) => {
    let s = el.tagName.toLowerCase();
    if (el.id) s += '#' + el.id;
    else if (typeof el.className === 'string' && el.className.trim()) s += '.' + el.className.trim().split(/\s+/).slice(0, 2).join('.');
    const t = (el.innerText || '').trim().replace(/\s+/g, ' ').slice(0, 30);
    return t ? s + ' "' + t + '"' : s;
  };
  const clippedByAncestor = (el) => {
    for (let a = el.parentElement; a && a !== body && a !== de; a = a.parentElement) {
      if (getComputedStyle(a).overflowX !== 'visible') return true;
    }
    return false;
  };
  const parse = (c) => {
    const m = /^rgba?\(([^)]+)\)$/.exec((c || '').trim());
    if (!m) return null;
    const p = m[1].split(/[\s,\/]+/).filter(Boolean).map((x) => x.endsWith('%') ? parseFloat(x) / 100 : Number(x));
    if (p.length < 3 || p.some((x) => isNaN(x))) return null;
    return [p[0], p[1], p[2], p.length > 3 ? p[3] : 1];
  };
  const lum = (c) => {
    const f = (v) => { v /= 255; return v <= 0.03928 ? v / 12.92 : Math.pow((v + 0.055) / 1.055, 2.4); };
    return 0.2126 * f(c[0]) + 0.7152 * f(c[1]) + 0.0722 * f(c[2]);
  };
  const blend = (top, bottom) => {
    const a = top[3];
    return [top[0] * a + bottom[0] * (1 - a), top[1] * a + bottom[1] * (1 - a), top[2] * a + bottom[2] * (1 - a), 1];
  };
  const bgOf = (el) => {
    const layers = [];
    for (let a = el; a; a = a.parentElement) {
      const cs = getComputedStyle(a);
      if (cs.backgroundImage && cs.backgroundImage !== 'none') return null;
      const c = parse(cs.backgroundColor);
      if (c === null && cs.backgroundColor && !/^(transparent|rgba\(0, 0, 0, 0\))$/.test(cs.backgroundColor)) return null;
      if (c && c[3] > 0) { layers.push(c); if (c[3] >= 1) break; }
    }
    let bg = [255, 255, 255, 1];
    for (let i = layers.length - 1; i >= 0; i--) bg = blend(layers[i], bg);
    return bg;
  };
  const rgb = (c) => 'rgb(' + c.slice(0, 3).map(Math.round).join(',') + ')';

  const overflowing = [], offscreen = [], low = [], small = [], targets = [], hidden = [];
  let media = 0, texts = 0, unknown = 0, scanned = 0, worst = null;
  const all = body ? body.querySelectorAll('*') : [];
  for (const el of all) {
    if (++scanned > 5000) break;
    const tag = el.tagName;
    if (tag === 'SCRIPT' || tag === 'STYLE' || tag === 'NOSCRIPT' || tag === 'TEMPLATE') continue;
    const cs = getComputedStyle(el);
    if (cs.display === 'none' || cs.visibility === 'hidden') continue;
    const r = el.getBoundingClientRect();
    if (r.width === 0 && r.height === 0) continue;
    if (/^(IMG|SVG|CANVAS|VIDEO|IFRAME|INPUT|OBJECT)$/i.test(tag)) media++;

    const crossesRight = r.right > vw + 1 && r.left < vw - 1;
    const crossesLeft = r.left < -1 && r.right > 1;
    if ((crossesRight || crossesLeft) && !clippedByAncestor(el)) {
      if (!overflowing.some((o) => o.el.contains(el))) overflowing.push({ el, right: Math.round(r.right), left: Math.round(r.left) });
    } else if ((r.left >= vw || r.right <= 0) && !offscreen.some((o) => o.contains(el))) {
      offscreen.push(el);
    }

    const hasText = Array.from(el.childNodes).some((n) => n.nodeType === 3 && n.textContent.trim().length > 1);
    if (hasText) {
      let op = 1;
      for (let a = el; a; a = a.parentElement) op *= parseFloat(getComputedStyle(a).opacity);
      if (op < 0.05) { hidden.push(el); continue; }
      texts++;
      const fs = parseFloat(cs.fontSize);
      const bold = parseInt(cs.fontWeight, 10) >= 700;
      if (fs < 12) small.push({ el, fs });
      const fg = parse(cs.color), bg = bgOf(el);
      if (!fg || !bg) unknown++;
      else {
        const fgc = fg[3] < 1 ? blend(fg, bg) : fg;
        const l1 = lum(fgc), l2 = lum(bg);
        const ratio = (Math.max(l1, l2) + 0.05) / (Math.min(l1, l2) + 0.05);
        const large = fs >= 24 || (bold && fs >= 18.66);
        const need = large ? 3 : 4.5;
        const item = { el, ratio: Math.round(ratio * 100) / 100, need, fg: rgb(fgc), bg: rgb(bg), fs };
        if (!worst || item.ratio < worst.ratio) worst = item;
        if (ratio < need) low.push(item);
      }
    }

    const interactive = tag === 'BUTTON' || tag === 'SELECT' || (tag === 'INPUT' && el.type !== 'hidden') || el.getAttribute('role') === 'button' || tag === 'A';
    const inlineLink = tag === 'A' && cs.display === 'inline' && el.parentElement && /^(P|LI|SPAN|TD|LABEL|SMALL|EM|STRONG)$/.test(el.parentElement.tagName);
    if (interactive && !inlineLink && (r.width < 24 || r.height < 24)) targets.push({ el, w: Math.round(r.width), h: Math.round(r.height) });
  }

  const broken = [];
  for (const a of document.querySelectorAll('a[href^="#"]')) {
    const h = a.getAttribute('href');
    if (!h || h.length < 2 || h === '#!') continue;
    let id = h.slice(1);
    try { id = decodeURIComponent(id); } catch (e) {}
    if (!document.getElementById(id) && document.getElementsByName(id).length === 0 && !broken.includes(h)) broken.push(h);
  }
  const brokenImgs = [];
  let noAlt = 0;
  for (const img of Array.from(document.images)) {
    if (img.complete && img.naturalWidth === 0) brokenImgs.push((img.currentSrc || img.src || '').slice(0, 80));
    if (!img.hasAttribute('alt')) noAlt++;
  }

  const ex = (arr, f, n) => arr.slice(0, n).map(f);
  low.sort((a, b) => a.ratio - b.ratio);
  return {
    viewport: { width: window.innerWidth, height: window.innerHeight, dpr: window.devicePixelRatio },
    client_width: vw,
    scroll_width: sw,
    scroll_height: Math.max(de.scrollHeight, body ? body.scrollHeight : 0),
    overflow_x: { html: getComputedStyle(de).overflowX, body: body ? getComputedStyle(body).overflowX : 'visible' },
    has_viewport_meta: !!document.querySelector('meta[name="viewport"]'),
    lang: de.getAttribute('lang') || '',
    title: (document.title || '').slice(0, 80),
    overflowing: { count: overflowing.length, examples: ex(overflowing, (o) => desc(o.el) + ' → ocupa de ' + o.left + 'px a ' + o.right + 'px (viewport ' + vw + 'px)', 5) },
    offscreen_count: offscreen.length,
    text_elements: texts,
    visible_media: media,
    contrast_unknown: unknown,
    min_contrast: worst ? desc(worst.el) + ' ' + worst.ratio + ':1 (' + worst.fg + ' sobre ' + worst.bg + ', ' + worst.fs + 'px)' : '',
    low_contrast: { count: low.length, examples: ex(low, (o) => desc(o.el) + ' ' + o.ratio + ':1 (mínimo ' + o.need + ') ' + o.fg + ' sobre ' + o.bg, 5) },
    small_text: { count: small.length, examples: ex(small, (o) => desc(o.el) + ' ' + o.fs + 'px', 3) },
    small_targets: { count: targets.length, examples: ex(targets, (o) => desc(o.el) + ' ' + o.w + 'x' + o.h + 'px', 3) },
    hidden_text: { count: hidden.length, examples: ex(hidden, desc, 3) },
    broken_anchors: broken.slice(0, 8),
    broken_images: brokenImgs.slice(0, 5),
    images_without_alt: noAlt,
    elements_scanned: scanned
  };
})()"##;

// ---------------------------------------------------------------------------------------------
// Sesión CDP sobre WebSocket
// ---------------------------------------------------------------------------------------------

struct Cdp {
    ws: WsClient,
    next_id: u64,
    events: Vec<Value>,
}

impl Cdp {
    /// Carga la página desde cero con ese tamaño de pantalla.
    async fn open(&mut self, url: &str, width: u32, height: u32, mobile: bool, settle_ms: u64) -> Result<(), String> {
        self.call("Emulation.setDeviceMetricsOverride", json!({ "width": width, "height": height, "deviceScaleFactor": 1, "mobile": mobile })).await?;
        self.events.clear();
        let nav = self.call("Page.navigate", json!({ "url": url })).await?;
        if let Some(err) = nav["errorText"].as_str().filter(|s| !s.is_empty()) {
            return Err(format!("el navegador no pudo cargar {}: {}", url, err));
        }
        self.wait_event("Page.loadEventFired", LOAD_TIMEOUT).await;
        tokio::time::sleep(Duration::from_millis(settle_ms)).await;
        Ok(())
    }

    async fn eval(&mut self, js: &str) -> Result<Value, String> {
        let r = self.call("Runtime.evaluate", json!({ "expression": js, "returnByValue": true, "awaitPromise": true })).await?;
        match r.get("exceptionDetails") {
            Some(ex) => Err(ex["exception"]["description"].as_str().or(ex["text"].as_str()).unwrap_or("excepción al medir").to_string()),
            None => Ok(r["result"]["value"].clone()),
        }
    }

    /// Envía una orden sin esperar su resultado.
    async fn send(&mut self, method: &str, params: Value) -> Result<(), String> {
        self.next_id += 1;
        self.ws.send_text(&json!({ "id": self.next_id, "method": method, "params": params }).to_string()).await
    }

    /// Contesta una petición de la página con lo que descargó `oai`.
    async fn fulfill(&mut self, request: Value, f: Fetched) -> Result<(), String> {
        let headers: Vec<Value> = f
            .headers
            .iter()
            .filter(|(k, _)| k.as_str() == "content-type" || k.as_str().starts_with("access-control-"))
            .filter_map(|(k, v)| Some(json!({ "name": k.as_str(), "value": v.to_str().ok()? })))
            .collect();
        let body = json!({ "requestId": request, "responseCode": f.status.as_u16(), "responseHeaders": headers, "body": BASE64.encode(&f.body) });
        self.send("Fetch.fulfillRequest", body).await
    }

    async fn refuse(&mut self, request: Value) -> Result<(), String> {
        self.send("Fetch.failRequest", json!({ "requestId": request, "errorReason": "BlockedByClient" })).await
    }

    async fn call(&mut self, method: &str, params: Value) -> Result<Value, String> {
        self.send(method, params).await?;
        let id = self.next_id;
        loop {
            let raw = self.ws.recv_text().await?;
            let msg: Value = serde_json::from_str(&raw).map_err(|e| format!("JSON CDP inválido: {}", e))?;
            if msg.get("id").and_then(|v| v.as_u64()) == Some(id) {
                if let Some(err) = msg.get("error") {
                    return Err(format!("CDP {} falló: {}", method, err));
                }
                return Ok(msg.get("result").cloned().unwrap_or(Value::Null));
            }
            self.push_event(msg);
        }
    }

    /// Espera un evento (p. ej. `Page.loadEventFired`). `recv_text` es cancel-safe, así que el
    /// timeout no deja la conexión a medio frame.
    async fn wait_event(&mut self, method: &str, timeout: Duration) -> bool {
        if self.events.iter().any(|e| e["method"] == method) {
            return true;
        }
        let deadline = Instant::now() + timeout;
        loop {
            let left = deadline.saturating_duration_since(Instant::now());
            if left.is_zero() {
                return false;
            }
            match tokio::time::timeout(left, self.ws.recv_text()).await {
                Ok(Ok(raw)) => {
                    if let Ok(msg) = serde_json::from_str::<Value>(&raw) {
                        let hit = msg["method"] == method;
                        self.push_event(msg);
                        if hit {
                            return true;
                        }
                    }
                }
                _ => return false,
            }
        }
    }

    fn push_event(&mut self, msg: Value) {
        if msg.get("method").is_some() && self.events.len() < MAX_EVENTS {
            self.events.push(msg);
        }
    }
}

/// Cliente WebSocket mínimo (RFC 6455) para `ws://` en loopback: sin TLS ni extensiones.
struct WsClient {
    stream: TcpStream,
    buf: Vec<u8>,
    partial: Vec<u8>,
    rng: u64,
}

impl WsClient {
    async fn connect(url: &str) -> Result<Self, String> {
        let rest = url
            .strip_prefix("ws://")
            .ok_or_else(|| format!("URL WebSocket no soportada: {}", url))?;
        let (host, path) = match rest.find('/') {
            Some(i) => (&rest[..i], &rest[i..]),
            None => (rest, "/"),
        };
        let stream = TcpStream::connect(host)
            .await
            .map_err(|e| format!("conexión CDP a {}: {}", host, e))?;
        let mut rng = seed();
        let key: Vec<u8> = (0..16).map(|_| next_rand(&mut rng) as u8).collect();
        let request = format!(
            "GET {} HTTP/1.1\r\nHost: {}\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Key: {}\r\nSec-WebSocket-Version: 13\r\n\r\n",
            path,
            host,
            BASE64.encode(key)
        );
        let mut ws = Self { stream, buf: Vec::new(), partial: Vec::new(), rng };
        ws.stream
            .write_all(request.as_bytes())
            .await
            .map_err(|e| format!("handshake CDP: {}", e))?;
        loop {
            if let Some(pos) = ws.buf.windows(4).position(|w| w == b"\r\n\r\n") {
                let head = String::from_utf8_lossy(&ws.buf[..pos]).to_string();
                ws.buf.drain(..pos + 4);
                let status = head.lines().next().unwrap_or("").to_string();
                if !status.contains(" 101") {
                    return Err(format!("handshake WebSocket rechazado: {}", status));
                }
                return Ok(ws);
            }
            if ws.buf.len() > 16 * 1024 {
                return Err("respuesta de handshake WebSocket demasiado grande".into());
            }
            ws.fill().await?;
        }
    }

    /// Lee más bytes del socket. Cancel-safe (`read` no pierde datos si se cancela).
    async fn fill(&mut self) -> Result<(), String> {
        let mut chunk = vec![0u8; 64 * 1024];
        let n = self
            .stream
            .read(&mut chunk)
            .await
            .map_err(|e| format!("lectura CDP: {}", e))?;
        if n == 0 {
            return Err("el navegador cerró la conexión CDP".into());
        }
        self.buf.extend_from_slice(&chunk[..n]);
        Ok(())
    }

    async fn send_frame(&mut self, opcode: u8, payload: &[u8]) -> Result<(), String> {
        let mask = (next_rand(&mut self.rng) as u32).to_be_bytes();
        let frame = encode_frame(opcode, payload, mask);
        self.stream
            .write_all(&frame)
            .await
            .map_err(|e| format!("escritura CDP: {}", e))
    }

    async fn send_text(&mut self, text: &str) -> Result<(), String> {
        self.send_frame(0x1, text.as_bytes()).await
    }

    /// Siguiente mensaje de texto completo. Los frames solo se consumen del buffer cuando están
    /// completos, así que cancelar esta función (timeout) no desincroniza el stream.
    async fn recv_text(&mut self) -> Result<String, String> {
        loop {
            match parse_frame(&self.buf)? {
                Some(frame) => {
                    self.buf.drain(..frame.consumed);
                    match frame.opcode {
                        0x0..=0x2 => {
                            self.partial.extend_from_slice(&frame.payload);
                            if self.partial.len() > MAX_WS_MESSAGE {
                                return Err("mensaje CDP demasiado grande".into());
                            }
                            if frame.fin {
                                let msg = std::mem::take(&mut self.partial);
                                return String::from_utf8(msg).map_err(|e| format!("mensaje CDP no UTF-8: {}", e));
                            }
                        }
                        0x8 => return Err("el navegador cerró la conexión CDP".into()),
                        0x9 => self.send_frame(0xA, &frame.payload).await?,
                        _ => {}
                    }
                }
                None => self.fill().await?,
            }
        }
    }
}

struct Frame {
    consumed: usize,
    fin: bool,
    opcode: u8,
    payload: Vec<u8>,
}

/// Extrae un frame completo del inicio de `buf` (`None` si aún faltan bytes).
fn parse_frame(buf: &[u8]) -> Result<Option<Frame>, String> {
    if buf.len() < 2 {
        return Ok(None);
    }
    let fin = buf[0] & 0x80 != 0;
    let opcode = buf[0] & 0x0f;
    let masked = buf[1] & 0x80 != 0;
    let (len, mut idx) = match buf[1] & 0x7f {
        126 => {
            if buf.len() < 4 {
                return Ok(None);
            }
            (u16::from_be_bytes([buf[2], buf[3]]) as u64, 4usize)
        }
        127 => {
            if buf.len() < 10 {
                return Ok(None);
            }
            let mut a = [0u8; 8];
            a.copy_from_slice(&buf[2..10]);
            (u64::from_be_bytes(a), 10usize)
        }
        n => (n as u64, 2usize),
    };
    if len > MAX_WS_MESSAGE as u64 {
        return Err("frame CDP demasiado grande".into());
    }
    let len = len as usize;
    let mask = if masked {
        if buf.len() < idx + 4 {
            return Ok(None);
        }
        let m = [buf[idx], buf[idx + 1], buf[idx + 2], buf[idx + 3]];
        idx += 4;
        Some(m)
    } else {
        None
    };
    if buf.len() < idx + len {
        return Ok(None);
    }
    let mut payload = buf[idx..idx + len].to_vec();
    if let Some(m) = mask {
        for (i, b) in payload.iter_mut().enumerate() {
            *b ^= m[i % 4];
        }
    }
    Ok(Some(Frame { consumed: idx + len, fin, opcode, payload }))
}

/// Frame cliente → servidor (siempre enmascarado, FIN=1).
fn encode_frame(opcode: u8, payload: &[u8], mask: [u8; 4]) -> Vec<u8> {
    let len = payload.len();
    let mut f = Vec::with_capacity(len + 14);
    f.push(0x80 | (opcode & 0x0f));
    if len < 126 {
        f.push(0x80 | len as u8);
    } else if len <= u16::MAX as usize {
        f.push(0x80 | 126);
        f.extend_from_slice(&(len as u16).to_be_bytes());
    } else {
        f.push(0x80 | 127);
        f.extend_from_slice(&(len as u64).to_be_bytes());
    }
    f.extend_from_slice(&mask);
    f.extend(payload.iter().enumerate().map(|(i, b)| b ^ mask[i % 4]));
    f
}

fn seed() -> u64 {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos() as u64)
        .unwrap_or(0x9E37_79B9_7F4A_7C15);
    (nanos ^ ((std::process::id() as u64) << 32)) | 1
}

fn next_rand(s: &mut u64) -> u64 {
    *s ^= *s << 13;
    *s ^= *s >> 7;
    *s ^= *s << 17;
    *s
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn frames_roundtrip_for_all_length_encodings() {
        for len in [0usize, 5, 125, 126, 300, 65_535, 70_000] {
            let payload: Vec<u8> = (0..len).map(|i| (i % 251) as u8).collect();
            let frame = encode_frame(0x1, &payload, [1, 2, 3, 4]);
            let parsed = parse_frame(&frame).unwrap().expect("frame completo");
            assert_eq!(parsed.consumed, frame.len(), "len {}", len);
            assert!(parsed.fin);
            assert_eq!(parsed.opcode, 0x1);
            assert_eq!(parsed.payload, payload, "len {}", len);
            // Un frame incompleto no se consume (cancel-safety).
            if !frame.is_empty() {
                assert!(parse_frame(&frame[..frame.len() - 1]).unwrap().is_none());
            }
        }
    }

    #[test]
    fn parses_unmasked_server_frames_back_to_back() {
        let mut buf = vec![0x81, 0x02, b'h', b'i', 0x89, 0x00];
        let first = parse_frame(&buf).unwrap().unwrap();
        assert_eq!(first.payload, b"hi");
        buf.drain(..first.consumed);
        let ping = parse_frame(&buf).unwrap().unwrap();
        assert_eq!(ping.opcode, 0x9);
        assert_eq!(ping.consumed, 2);
    }

    #[test]
    fn devtools_port_is_read_from_stderr_banner() {
        assert_eq!(
            port_from_devtools_line("DevTools listening on ws://127.0.0.1:53211/devtools/browser/ab-cd"),
            Some(53211)
        );
        assert_eq!(port_from_devtools_line("[1234:ERROR] algo"), None);
    }

    #[test]
    fn measurements_report_overflow_hidden_and_contrast() {
        let m = json!({
            "client_width": 375, "scroll_width": 375,
            "overflow_x": { "html": "visible", "body": "hidden" },
            "overflowing": { "count": 2, "examples": ["div.hero → ocupa de 0px a 520px (viewport 375px)"] },
            "text_elements": 40, "contrast_unknown": 0,
            "low_contrast": { "count": 1, "examples": ["p.muted 3.1:1 (mínimo 4.5)"] },
            "hidden_text": { "count": 5, "examples": [] },
            "small_text": { "count": 0 }, "small_targets": { "count": 0 },
            "broken_anchors": ["#docs"], "broken_images": [], "images_without_alt": 0,
            "has_viewport_meta": true, "lang": "es", "title": "Demo"
        });
        let vp = ViewportSpec { width: 375, height: 812, mobile: true, scale: 2.0 };
        let txt = format_measurements(&m, "mobile", &vp, &[], &[]);
        assert!(txt.contains("RECORTADOS"), "{}", txt);
        assert!(txt.contains("❌ 1 de 40 textos fallan"), "{}", txt);
        assert!(txt.contains("#docs"), "{}", txt);
        assert!(txt.contains("opacity≈0"), "{}", txt);
        assert!(!txt.contains("Ancho de maquetación"), "{}", txt);

        // Sin meta viewport, el móvil maqueta a 980px: no hay barra de scroll pero es un fallo.
        let wide = json!({ "client_width": 980, "scroll_width": 980, "overflow_x": { "html": "visible", "body": "visible" } });
        let txt = format_measurements(&wide, "mobile", &vp, &[], &[]);
        assert!(txt.contains("❌ la página se maqueta a 980px en un móvil de 375px"), "{}", txt);
    }
}
