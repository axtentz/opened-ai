//! Buscadores de `web_rag`, por orden: SearXNG propio → Tavily (solo con clave) → servicios gratuitos sin
//! clave ni cuenta (Parallel, TinyFish, Exa) → DuckDuckGo → APIs abiertas (GitHub, Hacker News, Wikipedia).
//! El que falla o llega a su límite descansa unos minutos y se pasa al siguiente.

use crate::config::{FreeServices, WebConfig};
use crate::core::sandbox::{self, Approval, ApprovalRequest, PermissionMode};
use crate::tools::web_fetch::{self, connection_error};
use crate::tools::web_pages::Cache;
use crate::tools::web_rag::{is_captcha_challenge, parse_ddg_html_results, strip_tags_and_entities};
use reqwest::Client;
use serde_json::{json, Value};
use std::collections::HashMap;
use std::env;
use std::future::Future;
use std::path::PathBuf;
use std::sync::{LazyLock, Mutex};
use std::time::{Duration, Instant};

const REST: Duration = Duration::from_secs(180);
const MAX_REPLY_BYTES: usize = 512 * 1024;
const AGENT: &str = concat!("opened-ai/", env!("CARGO_PKG_VERSION"));
/// Nombre con el que se pide permiso para usar los servicios gratuitos.
pub const PERMISSION: &str = "web_search";

#[derive(Debug, Clone, PartialEq)]
pub struct Hit {
    pub title: String,
    pub url: String,
    pub text: String,
}

impl Hit {
    fn new(title: &str, url: &str, text: &str) -> Self {
        Self { title: title.trim().into(), url: url.trim().into(), text: text.trim().into() }
    }
}

#[derive(Clone)]
pub struct Found {
    pub engine: String,
    pub hits: Vec<Hit>,
    /// Lo que conviene saber de esta búsqueda (buscador propio caído, resultados dudosos).
    pub notes: Vec<String>,
}

// ───────────────────────────── Servicios gratuitos sin clave ─────────────────────────────

#[derive(Clone, Copy)]
enum Kind {
    Parallel,
    TinyFish,
    Exa,
}

struct Service {
    name: &'static str,
    url: String,
    kind: Kind,
}

fn services() -> Vec<Service> {
    vec![
        Service { name: "Parallel", url: "https://search.parallel.ai/mcp".into(), kind: Kind::Parallel },
        Service { name: "TinyFish", url: "https://agent.tinyfish.ai/mcp".into(), kind: Kind::TinyFish },
        Service { name: "Exa", url: "https://mcp.exa.ai/mcp".into(), kind: Kind::Exa },
    ]
}

/// Una llamada MCP suelta por HTTP. La respuesta llega como JSON o como eventos `data:`.
async fn call_mcp(client: &Client, s: &Service, tool: &str, args: Value) -> Result<Value, String> {
    let mut req = client
        .post(&s.url)
        .timeout(Duration::from_secs(12))
        .header("User-Agent", AGENT)
        .header("Accept", "application/json, text/event-stream")
        .json(&json!({ "jsonrpc": "2.0", "id": 1, "method": "tools/call", "params": { "name": tool, "arguments": args } }));
    if matches!(s.kind, Kind::TinyFish) {
        req = req.header("X-TinyFish-Access-Mode", "keyless");
    }
    let resp = req.send().await.map_err(|e| connection_error(&e))?;
    match resp.status().as_u16() {
        200..=299 => {}
        429 => return Err("llegó a su límite gratuito".into()),
        code => return Err(format!("respondió HTTP {}", code)),
    }
    let body = web_fetch::read_body(resp, MAX_REPLY_BYTES).await?;
    let body = String::from_utf8_lossy(&body.body).into_owned();
    let result = std::iter::once(body.as_str())
        .chain(body.lines().filter_map(|l| l.strip_prefix("data:")))
        .filter_map(|p| serde_json::from_str::<Value>(p.trim()).ok())
        .find(|m| m.get("result").is_some() || m.get("error").is_some())
        .ok_or("no devolvió una respuesta válida")?;
    let said = |v: &Value| v.as_str().unwrap_or("").chars().take(80).collect::<String>().replace('\n', " ");
    if let Some(e) = result.get("error") {
        return Err(format!("falló: {}", said(&e["message"])));
    }
    let result = &result["result"];
    if result["isError"] == true {
        let why = said(&result["content"][0]["text"]);
        return Err(if why.to_lowercase().contains("limit") { "llegó a su límite gratuito".into() } else { format!("falló: {}", why) });
    }
    Ok(result.clone())
}

async fn ask_service(client: &Client, s: &Service, query: &str, limit: usize) -> Result<Vec<Hit>, String> {
    let (tool, args) = match s.kind {
        Kind::Parallel => ("web_search", json!({ "objective": query, "search_queries": [query] })),
        Kind::TinyFish => ("search", json!({ "query": query })),
        Kind::Exa => ("web_search_exa", json!({ "query": query, "numResults": limit })),
    };
    let reply = call_mcp(client, s, tool, args).await?;
    let text = reply["content"][0]["text"].as_str().unwrap_or("");
    if matches!(s.kind, Kind::Exa) {
        return Ok(parse_exa(text));
    }
    let parsed = match &reply["structuredContent"] {
        Value::Null => serde_json::from_str(text).map_err(|_| "cambió el formato de su respuesta".to_string())?,
        v => v.clone(),
    };
    let list = parsed["results"].as_array().ok_or("cambió el formato de su respuesta")?;
    Ok(list
        .iter()
        .map(|r| {
            let body = match r["excerpts"].as_array() {
                Some(e) => e.iter().filter_map(Value::as_str).collect::<Vec<_>>().join("\n"),
                None => r["snippet"].as_str().unwrap_or("").to_string(),
            };
            let url = r["url"].as_str().unwrap_or("");
            Hit::new(r["title"].as_str().filter(|t| !t.trim().is_empty()).unwrap_or(url), url, &body)
        })
        .collect())
}

fn parse_exa(text: &str) -> Vec<Hit> {
    text.split("\n\n---\n\n")
        .filter_map(|block| {
            let field = |name: &str| block.lines().find_map(|l| l.strip_prefix(name)).map(str::trim).filter(|v| !v.is_empty() && *v != "N/A");
            let url = field("URL:")?;
            let body = ["\nHighlights:", "\nText:"].iter().find_map(|k| block.split_once(k)).map_or("", |(_, b)| b);
            Some(Hit::new(field("Title:").unwrap_or(url), url, body))
        })
        .collect()
}

// ───────────────────────────── Descanso de los que fallan ─────────────────────────────

#[derive(Default)]
struct Rests(Mutex<HashMap<String, (Instant, String)>>);

impl Rests {
    /// Por qué no se debe usar ahora, si aún descansa.
    fn reason(&self, name: &str) -> Option<String> {
        let map = self.0.lock().ok()?;
        map.get(name).filter(|(until, _)| *until > Instant::now()).map(|(_, why)| why.clone())
    }
    fn start(&self, name: &str, why: &str) {
        if let Ok(mut m) = self.0.lock() {
            m.insert(name.into(), (Instant::now() + REST, why.into()));
        }
    }
}

static RESTS: LazyLock<Rests> = LazyLock::new(Rests::default);

/// El primero que encuentre algo. Lo que falló queda en `failed`.
async fn first_service(client: &Client, list: &[Service], rests: &Rests, query: &str, limit: usize, failed: &mut Vec<String>) -> Option<Found> {
    for s in list {
        if let Some(why) = rests.reason(s.name) {
            failed.push(format!("{} {}", s.name, why));
            continue;
        }
        match ask_service(client, s, query, limit).await {
            Ok(hits) => match keep_related(query, hits, limit) {
                (hits, notes) if !hits.is_empty() => return Some(Found { engine: s.name.into(), hits, notes }),
                _ => failed.push(format!("{} no encontró resultados", s.name)),
            },
            Err(why) => {
                rests.start(s.name, &why);
                failed.push(format!("{} {}", s.name, why));
            }
        }
    }
    None
}

// ───────────────────────────── Permiso ─────────────────────────────

fn permission_file() -> Option<PathBuf> {
    crate::config::user_config_dirs().into_iter().next().map(|d| d.join("web_search_allowed.txt"))
}

/// `Err` = por qué no se pueden usar. Se pregunta una vez: «siempre» se recuerda en el equipo y «no» hasta
/// cerrar `oai`. Sin nadie que responda, la consulta no se envía.
async fn may_use_services<F: Future<Output = Option<Approval>>>(
    web: &WebConfig,
    file: Option<PathBuf>,
    denied: &tokio::sync::Mutex<bool>,
    ask: impl FnOnce(ApprovalRequest) -> F,
) -> Result<(), String> {
    let off = || "Parallel, TinyFish y Exa sin permiso (`web.free_services: allow` los activa)".to_string();
    match web.free_services {
        FreeServices::Allow => return Ok(()),
        FreeServices::Deny => return Err(off()),
        FreeServices::Ask => {}
    }
    // Con el cerrojo tomado, dos subagentes a la vez no preguntan lo mismo dos veces
    let mut denied = denied.lock().await;
    if *denied {
        return Err(off());
    }
    if sandbox::mode() == PermissionMode::Yolo || file.as_ref().is_some_and(|f| f.exists()) {
        return Ok(());
    }
    let req = ApprovalRequest {
        tool: PERMISSION.into(),
        subject: "Buscar en internet con Parallel, TinyFish o Exa".into(),
        reason: "Son servicios gratuitos, sin clave ni cuenta. Reciben el texto de cada búsqueda, no tus archivos.".into(),
        agent: "oai".into(),
    };
    match ask(req).await {
        Some(Approval::Allow) => Ok(()),
        Some(Approval::AllowAlways) => {
            if let Some(f) = file {
                let _ = f.parent().map(std::fs::create_dir_all);
                let _ = std::fs::write(f, "Permitido buscar con Parallel, TinyFish y Exa. Borra este archivo para que oai vuelva a preguntar.\n");
            }
            Ok(())
        }
        Some(Approval::Deny) => {
            *denied = true;
            Err(off())
        }
        None => Err(off()),
    }
}

/// Estado para `oai status`.
pub fn services_status(web: &WebConfig) -> &'static str {
    match web.free_services {
        FreeServices::Deny => "DuckDuckGo y APIs abiertas (servicios gratuitos desactivados)",
        FreeServices::Ask if !permission_file().is_some_and(|f| f.exists()) => "Parallel, TinyFish y Exa, gratis y sin clave (pedirá permiso la primera vez); después DuckDuckGo",
        _ => "Parallel, TinyFish y Exa, gratis y sin clave; después DuckDuckGo",
    }
}

// ───────────────────────────── Relación con lo buscado ─────────────────────────────

pub fn fold(text: &str) -> String {
    text.to_lowercase()
        .chars()
        .map(|c| match c {
            'á' | 'à' | 'ä' | 'â' | 'ã' => 'a',
            'é' | 'è' | 'ë' | 'ê' => 'e',
            'í' | 'ì' | 'ï' | 'î' => 'i',
            'ó' | 'ò' | 'ö' | 'ô' | 'õ' => 'o',
            'ú' | 'ù' | 'ü' | 'û' => 'u',
            'ñ' => 'n',
            'ç' => 'c',
            c => c,
        })
        .collect()
}

/// Palabras con significado de la búsqueda, sin tildes ni plural.
pub fn terms(query: &str) -> Vec<String> {
    const EMPTY: &str = " a al and as at be by can como con cual cuales cuando de del desde do does donde el en entre es esta este for from hacer has hay how i in is it la las lo los mas me mi no o of on or para pero por porque que se ser si sin site sobre su sus the to un una uno use usar using what when where which why with y ";
    let mut out: Vec<String> = Vec::new();
    for w in fold(query).split(|c: char| !c.is_alphanumeric()) {
        if w.is_empty() || EMPTY.contains(&format!(" {} ", w)) {
            continue;
        }
        let stem = if w.len() > 4 { w.strip_suffix("es").or_else(|| w.strip_suffix('s')).unwrap_or(w) } else { w };
        if !out.iter().any(|t| t == stem) {
            out.push(stem.to_string());
        }
    }
    out
}

/// ¿Alguna palabra de `folded` empieza por `term`? Un número debe ser la palabra entera.
pub fn mentions(folded: &str, term: &str) -> bool {
    let number = term.chars().all(|c| c.is_ascii_digit());
    folded.match_indices(term).any(|(i, _)| {
        let before = folded[..i].chars().next_back().is_none_or(|c| !c.is_alphanumeric());
        before && (!number || folded[i + term.len()..].chars().next().is_none_or(|c| !c.is_ascii_digit()))
    })
}

fn matched(hit: &Hit, terms: &[String]) -> usize {
    let all = fold(&format!("{} {} {}", hit.title, hit.url, hit.text));
    terms.iter().filter(|t| mentions(&all, t)).count()
}

/// Quita lo que no nombra nada de lo buscado. Si es todo, puede ser que esté en otro idioma: se deja y se avisa.
fn keep_related(query: &str, hits: Vec<Hit>, limit: usize) -> (Vec<Hit>, Vec<String>) {
    let terms = terms(query);
    // Algún motor devuelve enlaces internos rotos (`http:///url?…`)
    let hits: Vec<Hit> = hits.into_iter().filter(|h| !h.title.is_empty() && has_host(&h.url)).collect();
    let related: Vec<Hit> = hits.iter().filter(|h| matched(h, &terms) > 0).take(limit).cloned().collect();
    if !related.is_empty() || hits.is_empty() || terms.is_empty() {
        return (if related.is_empty() { hits.into_iter().take(limit).collect() } else { related }, Vec::new());
    }
    let note = "Ningún resultado contiene las palabras buscadas: comprueba que traten del tema antes de usarlos".to_string();
    (hits.into_iter().take(limit).collect(), vec![note])
}

/// Las APIs abiertas devuelven algo aunque no venga al caso: ahí se exige la mitad de las palabras y una en el título.
fn keep_clearly_related(query: &str, hits: Vec<Hit>) -> Vec<Hit> {
    let terms = terms(query);
    let title = |h: &Hit| {
        let t = fold(&h.title);
        terms.iter().any(|w| mentions(&t, w))
    };
    hits.into_iter().filter(|h| terms.is_empty() || (matched(h, &terms) >= terms.len().div_ceil(2) && title(h))).collect()
}

fn has_host(url: &str) -> bool {
    // `Url::parse` acepta `http:///x` tomando `x` como host: se mira el texto original
    url.split_once("://").is_some_and(|(s, rest)| matches!(s, "http" | "https") && !rest.is_empty() && !rest.starts_with('/'))
}

/// Como mucho `cap` caracteres de `text`: el tramo de líneas que más nombra lo buscado.
fn best_part(text: &str, terms: &[String], cap: usize) -> String {
    let lines: Vec<String> = text
        .lines()
        .filter(|l| !l.trim().is_empty())
        .map(|l| {
            let body = l.trim_start();
            format!("{}{}", &l[..(l.len() - body.len()).min(8)], body.split_whitespace().collect::<Vec<_>>().join(" "))
        })
        .collect();
    let sizes: Vec<usize> = lines.iter().map(|l| l.chars().count() + 1).collect();
    if sizes.iter().sum::<usize>() <= cap {
        return lines.join("\n").trim().to_string();
    }
    let seen: Vec<Vec<bool>> = lines.iter().map(|l| { let f = fold(l); terms.iter().map(|t| mentions(&f, t)).collect() }).collect();
    let (mut best, mut best_score) = (0, 0);
    for start in 0..lines.len() {
        let (mut used, mut has, mut total) = (0, vec![false; terms.len()], 0);
        for i in start..lines.len() {
            // Una línea que no cabe entera se cortaría justo donde está lo buscado
            if i > start && used + sizes[i] > cap {
                break;
            }
            used += sizes[i];
            for (h, s) in has.iter_mut().zip(&seen[i]) {
                *h |= s;
                total += usize::from(*s);
            }
        }
        let score = has.iter().filter(|h| **h).count() * 1000 + total.min(999);
        // A igualdad, el que empieza más cerca de lo buscado: lo útil suele venir detrás
        if score > 0 && score >= best_score {
            (best, best_score) = (start, score);
        }
    }
    let part: String = lines[best..].join("\n").chars().take(cap.saturating_sub(2)).collect();
    format!("{}{}…", if best > 0 { "…" } else { "" }, part.trim())
}

/// Lista de resultados que cabe en `max_chars`: el texto de cada uno se reparte lo que queda.
pub fn list_results(found: &Found, query: &str, max_chars: usize) -> String {
    let terms = terms(query);
    let mut out = format!("🔍 [WEB RAG ({}) — {} resultados para `{}`]\n\n", found.engine, found.hits.len(), query);
    const REMINDER: &str = "Son resúmenes: antes de dar un dato o citar un enlace, ábrelo con `url`.\n";
    let mut used = out.chars().count() + REMINDER.chars().count();
    for (i, h) in found.hits.iter().enumerate() {
        let title: String = h.title.chars().take(120).collect();
        let head = format!("{}. **{}**\n   - URL: {}\n", i + 1, title, h.url);
        let share = max_chars.saturating_sub(used) / (found.hits.len() - i);
        let room = share.saturating_sub(head.chars().count() + 20);
        let mut entry = head;
        if room >= 60 && !h.text.is_empty() {
            entry.push_str(&format!("   - Resumen: {}\n", best_part(&h.text, &terms, room)));
        }
        entry.push('\n');
        used += entry.chars().count();
        out.push_str(&entry);
    }
    out + REMINDER
}

// ───────────────────────────── Búsqueda ─────────────────────────────

static SEARCHES: Cache<Found> = Cache::new(64);

/// Repetir una búsqueda en la misma sesión no vuelve a salir a internet.
pub async fn search(client: &Client, query: &str, web: &WebConfig) -> Result<Found, String> {
    let key = format!("{}|{}|{}", web.searxng().unwrap_or_default(), web.max_results, fold(query));
    if let Some(f) = SEARCHES.get(&key) {
        return Ok(f);
    }
    let found = search_now(client, query, web).await?;
    SEARCHES.put(&key, 1, found.clone());
    Ok(found)
}

async fn search_now(client: &Client, query: &str, web: &WebConfig) -> Result<Found, String> {
    static DENIED: LazyLock<tokio::sync::Mutex<bool>> = LazyLock::new(|| tokio::sync::Mutex::new(false));
    let limit = web.max_results.clamp(1, 10);
    // Lo que falla en un buscador propio se cuenta siempre; de los demás, solo si no se encontró nada mejor
    let mut own: Vec<String> = Vec::new();
    let mut failed: Vec<String> = Vec::new();

    if let Some(base) = web.searxng() {
        match search_searxng(client, &base, query, &web.language, limit).await {
            Ok(hits) => return Ok(Found { engine: "SearXNG".into(), hits, notes: Vec::new() }),
            Err(e) if !web.public_fallback => return Err(format!("[ERROR web_rag]: SearXNG {}", e)),
            Err(e) => own.push(format!("SearXNG {}", e)),
        }
    }
    let with_own = |mut f: Found, own: Vec<String>| {
        f.notes.splice(0..0, own);
        f
    };
    if let Ok(key) = env::var("TAVILY_API_KEY") {
        if !key.trim().is_empty() {
            match search_tavily(client, key.trim(), query, limit).await {
                Some(hits) => return Ok(with_own(Found { engine: "Tavily".into(), hits, notes: Vec::new() }, own)),
                None => own.push("Tavily no devolvió resultados".into()),
            }
        }
    }
    match may_use_services(web, permission_file(), &DENIED, sandbox::ask_person).await {
        Ok(()) => {
            if let Some(f) = first_service(client, &services(), &RESTS, query, limit, &mut failed).await {
                return Ok(with_own(f, own));
            }
        }
        Err(why) => failed.push(why),
    }
    match RESTS.reason("DuckDuckGo") {
        Some(why) => failed.push(format!("DuckDuckGo {}", why)),
        None => match search_duckduckgo(client, query).await {
            Ok(hits) => match keep_related(query, hits, limit) {
                (hits, notes) if !hits.is_empty() => return Ok(with_own(Found { engine: "DuckDuckGo".into(), hits, notes }, own)),
                _ => failed.push("DuckDuckGo no devolvió resultados".into()),
            },
            Err(why) => {
                RESTS.start("DuckDuckGo", &why);
                failed.push(format!("DuckDuckGo {}", why));
            }
        },
    }
    own.extend(failed);
    let hits = keep_clearly_related(query, search_open_tech_apis(client, query, &web.language).await);
    if hits.is_empty() {
        return Err(format!(
            "[ERROR web_rag]: sin resultados útiles para `{}` ({}; GitHub, Hacker News y Wikipedia no tienen nada relacionado). Reformula con menos palabras o lee una `url` directa. Si sigue sin aparecer, dilo en tu respuesta: no lo completes de memoria.",
            query,
            own.join("; ")
        ));
    }
    Ok(Found { engine: "GitHub + HackerNews + Wikipedia".into(), hits, notes: own })
}

async fn search_duckduckgo(client: &Client, query: &str) -> Result<Vec<Hit>, String> {
    let url = format!("https://html.duckduckgo.com/html/?q={}", urlencoding_simple(query));
    let resp = client.get(&url).send().await.map_err(|e| connection_error(&e))?;
    if !resp.status().is_success() {
        return Err(format!("respondió HTTP {}", resp.status().as_u16()));
    }
    let html = resp.text().await.map_err(|e| format!("falló: {}", e))?;
    if is_captcha_challenge(&html) {
        return Err("pidió CAPTCHA".into());
    }
    Ok(parse_ddg_html_results(&html, 20).iter().map(|(t, u, s)| Hit::new(t, u, s)).collect())
}

/// Consulta la API JSON de SearXNG. El error dice qué falla y cómo arreglarlo.
async fn search_searxng(
    client: &Client,
    base_url: &str,
    query: &str,
    language: &str,
    limit: usize,
) -> Result<Vec<Hit>, String> {
    let mut url = format!("{}/search?q={}&format=json", base_url, urlencoding_simple(query));
    if !language.trim().is_empty() {
        url.push_str(&format!("&language={}", urlencoding_simple(language.trim())));
    }
    let resp = client.get(&url).send().await.map_err(|e| format!("({}) {}", base_url, connection_error(&e)))?;
    match resp.status().as_u16() {
        200..=299 => {}
        403 => return Err("rechazó el formato JSON: añade `json` a `search.formats` en su settings.yml".into()),
        429 => return Err("limitó las peticiones: pon `server.limiter: false` en tu instancia".into()),
        s => return Err(format!("respondió HTTP {}", s)),
    }
    let val: Value = resp.json().await.map_err(|_| "no devolvió JSON (¿la URL es de SearXNG?)".to_string())?;
    let text = |v: &Value| strip_tags_and_entities(v.as_str().unwrap_or("")).trim().to_string();
    let results: Vec<_> = val["results"]
        .as_array()
        .into_iter()
        .flatten()
        .map(|i| Hit::new(&text(&i["title"]), i["url"].as_str().unwrap_or(""), &text(&i["content"])))
        .filter(|h| !h.title.is_empty() && has_host(&h.url))
        .take(limit)
        .collect();
    if !results.is_empty() {
        return Ok(results);
    }
    let down: Vec<String> = val["unresponsive_engines"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|e| Some(format!("{}: {}", e[0].as_str()?, e[1].as_str().unwrap_or("sin respuesta"))))
        .collect();
    Err(if down.is_empty() {
        "no encontró resultados".into()
    } else {
        format!("no encontró resultados (motores que fallaron: {}). Puede ser pasajero; si se repite, activa otros en su settings.yml", down.join(", "))
    })
}

/// Estado de la instancia para `oai status`.
pub async fn searxng_status(base: &str) -> String {
    let Ok(client) = Client::builder().timeout(Duration::from_secs(15)).build() else {
        return format!("SearXNG {}", base);
    };
    match search_searxng(&client, base, "wikipedia", "", 1).await {
        Ok(_) => format!("[OK] SearXNG {}", base),
        Err(e) => format!("[WARN] SearXNG {}: {}", base, e),
    }
}

async fn search_tavily(client: &Client, api_key: &str, query: &str, limit: usize) -> Option<Vec<Hit>> {
    let payload = json!({ "api_key": api_key, "query": query, "max_results": limit });
    let val: Value = client.post("https://api.tavily.com/search").json(&payload).send().await.ok()?.json().await.ok()?;
    let field = |i: &Value, k: &str| i[k].as_str().unwrap_or("").to_string();
    let hits: Vec<Hit> = val["results"]
        .as_array()?
        .iter()
        .take(limit)
        .map(|i| Hit::new(&field(i, "title"), &field(i, "url"), &field(i, "content")))
        .filter(|h| !h.title.is_empty() && has_host(&h.url))
        .collect();
    Some(hits).filter(|h| !h.is_empty())
}

/// Wikipedia en español si la pregunta lo está; si no, en el idioma configurado o en inglés.
fn wikipedia_language(query: &str, configured: &str) -> String {
    const SPANISH: &str = " como con cual cuales cuando cuanto cuantos de del desde donde el en es esta este hay la las lo los para por que quien se sin sobre su un una y ";
    let q = query.to_lowercase();
    if q.contains(['ñ', '¿', '¡', 'á', 'í', 'ó', 'ú']) || q.split_whitespace().any(|w| SPANISH.contains(&format!(" {} ", w))) {
        return "es".into();
    }
    let code: String = configured.trim().chars().take_while(|c| c.is_ascii_alphabetic()).collect::<String>().to_lowercase();
    if (2..=3).contains(&code.len()) && code != "all" { code } else { "en".into() }
}

/// Consulta paralela a APIs técnicas públicas (GitHub + HackerNews + Wikipedia) sin CAPTCHAs
async fn search_open_tech_apis(client: &Client, query: &str, language: &str) -> Vec<Hit> {
    let wiki = wikipedia_language(query, language);
    let enc = urlencoding_simple(query);
    let gh_url = format!(
        "https://api.github.com/search/repositories?q={}&sort=stars&per_page=3",
        enc
    );
    let hn_url = format!(
        "https://hn.algolia.com/api/v1/search?query={}&tags=story&hitsPerPage=3",
        enc
    );
    let wp_url = format!(
        "https://{}.wikipedia.org/w/api.php?action=query&list=search&srsearch={}&format=json&srlimit=2",
        wiki, enc
    );

    let (gh_res, hn_res, wp_res) = tokio::join!(
        client
            .get(&gh_url)
            .header("Accept", "application/vnd.github+json")
            .header("User-Agent", AGENT)
            .send(),
        client.get(&hn_url).send(),
        client
            .get(&wp_url)
            .header("User-Agent", AGENT)
            .send()
    );

    let mut out = Vec::new();

    if let Ok(resp) = gh_res {
        if let Ok(val) = resp.json::<Value>().await {
            if let Some(items) = val["items"].as_array() {
                for repo in items.iter().take(3) {
                    let name = repo["full_name"].as_str().unwrap_or("");
                    let url = repo["html_url"].as_str().unwrap_or("");
                    let desc = repo["description"].as_str().unwrap_or("Sin descripción");
                    let stars = repo["stargazers_count"].as_u64().unwrap_or(0);
                    if !name.is_empty() && !url.is_empty() {
                        out.push(Hit::new(&format!("[GitHub ★{}] {}", stars, name), url, desc));
                    }
                }
            }
        }
    }

    if let Ok(resp) = hn_res {
        if let Ok(val) = resp.json::<Value>().await {
            if let Some(hits) = val["hits"].as_array() {
                for hit in hits.iter().take(3) {
                    let title = hit["title"].as_str().unwrap_or("");
                    let obj_id = hit["objectID"].as_str().unwrap_or("");
                    let url = hit["url"]
                        .as_str()
                        .filter(|u| !u.is_empty())
                        .map(|s| s.to_string())
                        .unwrap_or_else(|| format!("https://news.ycombinator.com/item?id={}", obj_id));
                    let pts = hit["points"].as_u64().unwrap_or(0);
                    if !title.is_empty() {
                        out.push(Hit::new(&format!("[HN {} pts] {}", pts, title), &url, &format!("Discusión técnica en Hacker News (id={})", obj_id)));
                    }
                }
            }
        }
    }

    if let Ok(resp) = wp_res {
        if let Ok(val) = resp.json::<Value>().await {
            if let Some(items) = val["query"]["search"].as_array() {
                for item in items.iter().take(2) {
                    let title = item["title"].as_str().unwrap_or("");
                    let snippet = strip_tags_and_entities(item["snippet"].as_str().unwrap_or(""));
                    if !title.is_empty() {
                        let slug = title.replace(' ', "_");
                        out.push(Hit::new(&format!("[Wikipedia] {}", title), &format!("https://{}.wikipedia.org/wiki/{}", wiki, slug), &snippet));
                    }
                }
            }
        }
    }

    out
}

fn urlencoding_simple(s: &str) -> String {
    let mut out = String::new();
    for b in s.bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                out.push(b as char)
            }
            b' ' => out.push('+'),
            _ => out.push_str(&format!("%{:02X}", b)),
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Arc;

    async fn server(status: &'static str, body: String) -> (String, Arc<AtomicUsize>) {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let (url, hits) = (format!("http://{}/mcp", l.local_addr().unwrap()), Arc::new(AtomicUsize::new(0)));
        let seen = hits.clone();
        tokio::spawn(async move {
            while let Ok((mut s, _)) = l.accept().await {
                seen.fetch_add(1, Ordering::SeqCst);
                let _ = s.read(&mut [0u8; 8192]).await;
                let _ = s.write_all(format!("HTTP/1.1 {}\r\nconnection: close\r\n\r\n{}", status, body).as_bytes()).await;
            }
        });
        (url, hits)
    }
    fn hit(title: &str, text: &str) -> Hit {
        Hit::new(title, "https://example.com/a", text)
    }

    #[tokio::test]
    async fn a_service_at_its_limit_rests_and_the_next_one_answers() {
        let quota = json!({ "result": { "isError": true, "content": [{ "type": "text", "text": "You've hit the free MCP rate limit." }] } });
        let list = json!({ "result": { "structuredContent": { "results": [{ "url": "https://docs.rs/tokio", "title": null, "excerpts": ["tokio select", "cancel safety"] }] }, "content": [] } });
        let exa = json!({ "result": { "content": [{ "type": "text", "text": "Title: Tokio select\nURL: https://tokio.rs/x\nPublished: N/A\nHighlights:\ncancel safety\n\n---\n\nTitle: N/A\nURL: https://b.dev/\nText: tokio" }] } });
        let (a, a_hits) = server("200 OK", quota.to_string()).await;
        let (b, b_hits) = server("429 Too Many Requests", String::new()).await;
        let (c, _) = server("200 OK", format!("event: message\ndata: {}\n\n", exa)).await;
        let (d, _) = server("200 OK", list.to_string()).await;
        let service = |name, url: &str, kind| Service { name, url: url.into(), kind };
        let services = [service("A", &a, Kind::TinyFish), service("B", &b, Kind::Parallel), service("C", &c, Kind::Exa)];
        let (client, rests) = (Client::new(), Rests::default());
        for _ in 0..2 {
            let mut failed = Vec::new();
            let f = first_service(&client, &services, &rests, "tokio select cancel", 5, &mut failed).await.unwrap();
            assert_eq!((f.engine.as_str(), f.hits.len(), f.hits[1].title.as_str()), ("C", 2, "https://b.dev/"));
            assert_eq!(f.hits[0].text, "cancel safety");
            assert_eq!(failed, ["A llegó a su límite gratuito", "B llegó a su límite gratuito"]);
        }
        assert_eq!((a_hits.load(Ordering::SeqCst), b_hits.load(Ordering::SeqCst)), (1, 1), "el que falla no se vuelve a llamar enseguida");
        let f = first_service(&client, &[service("D", &d, Kind::Parallel)], &rests, "tokio", 5, &mut Vec::new()).await.unwrap();
        assert_eq!(f.hits, [Hit::new("https://docs.rs/tokio", "https://docs.rs/tokio", "tokio select\ncancel safety")]);
    }

    /// Sale a internet: `cargo test -- --ignored every_free_service --nocapture`.
    #[tokio::test]
    #[ignore]
    async fn every_free_service_answers() {
        for s in services() {
            let t0 = Instant::now();
            let hits = ask_service(&Client::new(), &s, "tokio select cancel safety", 5).await;
            let shown = hits.as_ref().map(|h| h.iter().map(|h| format!("{} ({} car.)", h.url, h.text.len())).collect::<Vec<_>>());
            println!("{} en {:.1} s: {:?}", s.name, t0.elapsed().as_secs_f32(), shown);
            assert!(hits.is_ok_and(|h| !h.is_empty()), "{}", s.name);
        }
        let open = search_open_tech_apis(&Client::new(), "historia de Quito", "").await;
        println!("APIs abiertas: {:?}", open.iter().map(|h| &h.url).collect::<Vec<_>>());
        assert!(open.iter().any(|h| h.url.contains("es.wikipedia.org")));
    }

    #[test]
    fn unrelated_results_are_dropped_or_flagged() {
        let q = "precio dólar hoy Colombia";
        let milei = hit("Javier Milei", "The dollar in Colombia rose");
        assert!(keep_clearly_related(q, vec![milei.clone()]).is_empty());
        assert_eq!(keep_clearly_related(q, vec![hit("Precio del DOLAR", "TRM")]).len(), 1);
        assert!(keep_clearly_related("tokio select cancel safety", vec![hit("Tokyo", "Tokyo is the capital")]).is_empty());
        let (kept, notes) = keep_related(q, vec![milei, hit("Otra cosa", "nada")], 5);
        assert!(kept.len() == 1 && notes.is_empty());
        // En otro idioma puede ser justo lo buscado: se conserva, con aviso
        let (kept, notes) = keep_related("receta de pan casero", vec![hit("Homemade bread", "flour")], 5);
        assert!(kept.len() == 1 && notes.len() == 1);
        assert_eq!(terms("¿Cómo usar los ejercicios de Rust 24?"), ["ejercicio", "rust", "24"]);
        let wiki = |q: &str, l: &str| wikipedia_language(q, l);
        assert_eq!((wiki("historia de Quito", ""), wiki("tokio select", ""), wiki("tokio select", "fr-FR"), wiki("tokio", "all")), ("es".into(), "en".into(), "fr".into(), "en".into()));
        assert!(mentions("node v24 24.1", "24") && !mentions("puerto 2400", "24"));
    }

    #[test]
    fn long_results_fit_the_limit_and_keep_what_was_searched() {
        let long = format!("{}\n    Cancel safety: select! puede descartar datos\n{}", "relleno sin relación\n".repeat(200), "más relleno ñ\n".repeat(200));
        let hits = (0..5).map(|i| hit(&format!("Tokio {}", i), &long)).collect();
        let found = Found { engine: "Parallel".into(), hits, notes: Vec::new() };
        for max in [500, 1500, 5000] {
            let out = list_results(&found, "tokio select cancel safety", max);
            assert!(out.chars().count() <= max.max(700), "{} > {}", out.chars().count(), max);
            assert_eq!(out.matches("- URL:").count(), 5);
        }
        assert_eq!(list_results(&found, "tokio select cancel safety", 5000).matches("Cancel safety: select!").count(), 5);
    }

    #[tokio::test]
    async fn free_services_need_permission_once() {
        let web = |free_services| WebConfig { free_services, ..Default::default() };
        let no_one = |_| async { None };
        let never = |_| async { panic!("no debía preguntar") };
        let denied = || tokio::sync::Mutex::new(false);
        assert!(may_use_services(&web(FreeServices::Allow), None, &denied(), never).await.is_ok());
        assert!(may_use_services(&web(FreeServices::Deny), None, &denied(), never).await.is_err());
        assert!(may_use_services(&web(FreeServices::Ask), None, &denied(), no_one).await.is_err());
        let file = std::env::temp_dir().join(format!("oai_web_{}", std::process::id())).join("permiso.txt");
        let ask = web(FreeServices::Ask);
        assert!(may_use_services(&ask, Some(file.clone()), &denied(), |_| async { Some(Approval::Allow) }).await.is_ok() && !file.exists());
        assert!(may_use_services(&ask, Some(file.clone()), &denied(), |_| async { Some(Approval::AllowAlways) }).await.is_ok() && file.exists());
        assert!(may_use_services(&ask, Some(file.clone()), &denied(), never).await.is_ok());
        let _ = std::fs::remove_dir_all(file.parent().unwrap());
        let said_no = denied();
        assert!(may_use_services(&ask, None, &said_no, |_| async { Some(Approval::Deny) }).await.is_err());
        assert!(may_use_services(&ask, None, &said_no, never).await.is_err());
    }
}
