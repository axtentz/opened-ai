use crate::core::client::{next_call_id, FunctionCall, ToolCall};
use regex::Regex;
use serde_json::{Map, Value};
use std::collections::{HashMap, HashSet, VecDeque};
use std::hash::{DefaultHasher, Hash, Hasher};
use std::sync::OnceLock;

fn re_tool_call_tag() -> &'static Regex {
    static R: OnceLock<Regex> = OnceLock::new();
    R.get_or_init(|| Regex::new(r"(?s)<tool_call>\s*(\{.*?\})\s*</tool_call>").unwrap())
}
fn re_code_fence() -> &'static Regex {
    static R: OnceLock<Regex> = OnceLock::new();
    R.get_or_init(|| Regex::new(r"(?s)```(?:tool_call|json)?\s*(\{.*?\})\s*```").unwrap())
}
fn re_xml_function() -> &'static Regex {
    static R: OnceLock<Regex> = OnceLock::new();
    R.get_or_init(|| Regex::new(r"(?s)<function=([A-Za-z0-9_\-]+)>(.*?)(</function>|\z)").unwrap())
}
fn re_xml_param() -> &'static Regex {
    static R: OnceLock<Regex> = OnceLock::new();
    R.get_or_init(|| Regex::new(r"(?s)<parameter=([A-Za-z0-9_\-]+)>\n?(.*?)\n?(</parameter>|\z)").unwrap())
}

/// Parámetros de una llamada con etiquetas. `closed`: llegó su `</function>`, así que un último parámetro sin
/// cerrar está completo. `None` si algo quedó a medias o sin reconocer: ejecutarla sería inventar el resto.
fn xml_params(body: &str, closed: bool) -> Option<Vec<(String, String)>> {
    let (mut found, mut end) = (Vec::new(), 0);
    for p in re_xml_param().captures_iter(body) {
        let whole = p.get(0)?;
        if !body[end..whole.start()].trim().is_empty() || (p[3].is_empty() && !closed) {
            return None;
        }
        end = whole.end();
        found.push((p[1].to_string(), p[2].to_string()));
    }
    body[end..].trim().is_empty().then_some(found)
}

/// Nombres con los que se enseña a algunos agentes a entregar su respuesta. Aquí basta con escribirla.
const CLOSING_CALLS: &[&str] = &["finish", "submit", "final_answer", "attempt_completion", "complete_task", "task_complete", "task_done"];

/// Si el modelo «llama» a una herramienta para terminar, el texto que quería entregar.
pub fn closing_answer(content: &str, calls: &[ToolCall], allowed: &[String]) -> Option<String> {
    let call = calls.first().map(|c| &c.function).filter(|f| CLOSING_CALLS.contains(&f.name.as_str()) && !allowed.contains(&f.name))?;
    let args: Value = serde_json::from_str(&call.arguments).unwrap_or_default();
    let given = args.as_object().into_iter().flatten().filter_map(|(_, v)| v.as_str()).max_by_key(|t| t.len()).unwrap_or("").trim();
    let said = content.split("<function=").next().unwrap_or("").trim();
    let answer = if given.len() * 2 >= said.len() { given } else { said };
    (!answer.is_empty()).then(|| answer.to_string())
}

/// Parser tolerante para modelos locales que no emiten `tool_calls` nativos.
/// Reconoce, en orden: `<tool_call>{json}</tool_call>` (Hermes/Qwen), `<function=x><parameter=y>`
/// (Qwen3-Coder XML) y, solo si el nombre está en `allowed`, bloques ```json {"name":…}```.
/// Esto último evita ejecutar por accidente un ejemplo JSON incluido en una respuesta final.
/// Un objeto JSON suelto que ocupa TODA la respuesta (`{"name":…,"arguments":…}`) también se
/// acepta si la tool está permitida: los modelos de 1-4B lo emiten así a menudo.
///
/// Los `tool_calls` nativos siempre tienen prioridad; si sus `arguments` traen errores típicos
/// de modelos pequeños (saltos de línea sin escapar, `\s` inválido, comas finales) se reparan.
/// Nunca se "completa" un JSON truncado: ejecutar un `write_file` a medias sería peor que pedir
/// un reintento.
pub fn extract_tolerant_tool_calls(
    content: &str,
    existing: &[ToolCall],
    allowed: &[String],
) -> Vec<ToolCall> {
    if !existing.is_empty() {
        return existing
            .iter()
            .map(|tc| {
                let mut tc = tc.clone();
                if serde_json::from_str::<Value>(tc.function.arguments.trim()).is_err() {
                    if let Some(v) = repair_json(&tc.function.arguments).filter(|v| v.is_object()) {
                        tc.function.arguments = v.to_string();
                    }
                }
                tc
            })
            .collect();
    }

    let mut extracted: Vec<ToolCall> = re_tool_call_tag()
        .captures_iter(content)
        .filter_map(|cap| parse_json_tool_block(&cap[1]))
        .collect();
    if !extracted.is_empty() {
        return extracted;
    }

    for cap in re_xml_function().captures_iter(content) {
        let name = cap[1].to_string();
        let mut args = Map::new();
        let Some(params) = xml_params(&cap[2], !cap[3].is_empty()) else { continue };
        for (key, raw) in params {
            // El texto se respeta tal cual: el contenido de un `package.json` no es un objeto de argumentos
            let val = (!crate::tools::args::is_text_param(&name, &key))
                .then_some(&raw)
                .and_then(|r| serde_json::from_str::<Value>(r).ok())
                .filter(|v| v.is_number() || v.is_boolean() || v.is_array() || v.is_object())
                .unwrap_or(Value::String(raw));
            args.insert(key, val);
        }
        extracted.push(ToolCall {
            id: next_call_id(),
            call_type: "function".to_string(),
            function: FunctionCall {
                name,
                arguments: Value::Object(args).to_string(),
            },
        });
    }
    if !extracted.is_empty() {
        return extracted;
    }

    let is_allowed = |tc: &ToolCall| allowed.iter().any(|a| a == &tc.function.name);
    extracted = re_code_fence()
        .captures_iter(content)
        .filter_map(|cap| parse_json_tool_block(&cap[1]))
        .filter(is_allowed)
        .collect();
    if !extracted.is_empty() {
        return extracted;
    }

    // Objeto JSON suelto que es toda la respuesta (sin etiquetas ni fences)
    let whole = content.trim();
    if whole.starts_with('{') && whole.ends_with('}') {
        if let Some(tc) = parse_json_tool_block(whole).filter(is_allowed) {
            return vec![tc];
        }
    }
    Vec::new()
}

/// Reintentos que se conceden a un modelo cuya tool call en texto no se pudo interpretar.
pub const MAX_MALFORMED_TOOL_RETRIES: usize = 2;

/// Repara errores frecuentes de JSON en modelos pequeños sin inventar contenido:
/// - saltos de línea, tabs y retornos de carro crudos dentro de strings → escapados;
/// - `\'` → `'`, y otros escapes inválidos (`\s`, `\d`…) → barra invertida literal;
/// - comas finales antes de `}` o `]`.
///
/// Devuelve `None` si tras reparar sigue sin ser JSON válido (p. ej. truncado).
pub fn repair_json(raw: &str) -> Option<Value> {
    let raw = raw.trim();
    if raw.is_empty() {
        return None;
    }
    let mut out = String::with_capacity(raw.len() + 16);
    let mut in_string = false;
    let mut chars = raw.chars().peekable();
    while let Some(c) = chars.next() {
        if in_string {
            match c {
                '"' => {
                    in_string = false;
                    out.push(c);
                }
                '\\' => match chars.peek().copied() {
                    Some(n @ ('"' | '\\' | '/' | 'b' | 'f' | 'n' | 'r' | 't' | 'u')) => {
                        out.push('\\');
                        out.push(n);
                        chars.next();
                    }
                    Some('\'') => {
                        out.push('\'');
                        chars.next();
                    }
                    _ => out.push_str("\\\\"),
                },
                '\n' => out.push_str("\\n"),
                '\r' => out.push_str("\\r"),
                '\t' => out.push_str("\\t"),
                c if (c as u32) < 0x20 => out.push_str(&format!("\\u{:04x}", c as u32)),
                _ => out.push(c),
            }
        } else {
            match c {
                '"' => {
                    in_string = true;
                    out.push(c);
                }
                '}' | ']' => {
                    let trimmed_len = out.trim_end().len();
                    if out[..trimmed_len].ends_with(',') {
                        out.truncate(trimmed_len - 1);
                    }
                    out.push(c);
                }
                _ => out.push(c),
            }
        }
    }
    if in_string {
        return None;
    }
    serde_json::from_str(&out).ok()
}

fn parse_lenient(raw: &str) -> Option<Value> {
    serde_json::from_str(raw.trim()).ok().or_else(|| repair_json(raw))
}

fn re_named_tool_json() -> &'static Regex {
    static R: OnceLock<Regex> = OnceLock::new();
    R.get_or_init(|| Regex::new(r#""(?:name|tool)"\s*:\s*"([A-Za-z0-9_\-]+)""#).unwrap())
}

/// Si la respuesta parece un intento de tool call que no se pudo interpretar (JSON roto,
/// etiqueta sin cerrar, formato inventado), devuelve el mensaje correctivo para el modelo.
/// Así el bucle pide un reintento en vez de tomar el intento fallido como respuesta final.
pub fn malformed_tool_call_hint(content: &str, allowed: &[String]) -> Option<String> {
    let has_tag = content.contains("<tool_call>")
        || content.contains("</tool_call>")
        || content.contains("<function=")
        || content.contains("<tool_code>")
        || allowed.iter().any(|a| content.contains(&format!("<function>{}", a)));
    let named_tool = re_named_tool_json()
        .captures_iter(content)
        .map(|c| c[1].to_string())
        .find(|n| allowed.iter().any(|a| a == n));
    if !has_tag && named_tool.is_none() {
        return None;
    }
    let which = named_tool.map(|n| format!(" (`{}`)", n)).unwrap_or_default();
    Some(format!(
        "[ERROR FORMATO DE HERRAMIENTA]: Intentaste invocar una herramienta{} pero la llamada no es válida: \
         está incompleta o mal escrita. Vuelve a emitir SOLO esa llamada, entera y en el formato que se te indicó: \
         si usa etiquetas, cierra cada `<parameter=…>` y la `<function=…>`; si es JSON, comillas dobles y saltos de \
         línea como \\n. Si ya terminaste, responde el resumen final sin bloques de herramienta.",
        which
    ))
}

pub(crate) fn parse_json_tool_block(raw_json: &str) -> Option<ToolCall> {
    let val: Value = parse_lenient(raw_json)?;
    let name = val
        .get("name")
        .or_else(|| val.get("tool"))
        .and_then(|v| v.as_str())?
        .to_string();

    let args_val = val
        .get("arguments")
        .or_else(|| val.get("args"))
        .or_else(|| val.get("parameters"))
        .cloned()
        .unwrap_or_else(|| Value::Object(Map::new()));

    let arguments = if let Some(s) = args_val.as_str() {
        // `arguments` como string JSON: repararlo también si viene roto
        match serde_json::from_str::<Value>(s.trim()) {
            Ok(_) => s.to_string(),
            Err(_) => repair_json(s).map(|v| v.to_string()).unwrap_or_else(|| s.to_string()),
        }
    } else {
        serde_json::to_string(&args_val).ok()?
    };

    Some(ToolCall {
        id: next_call_id(),
        call_type: "function".to_string(),
        function: FunctionCall { name, arguments },
    })
}

/// Firma canónica: el JSON se re-serializa con claves ordenadas para que variaciones de
/// espacios u orden de claves no evadan la detección.
fn signature(tool_name: &str, arguments: &str) -> String {
    let canon = serde_json::from_str::<Value>(arguments)
        .map(|v| v.to_string())
        .unwrap_or_else(|_| arguments.split_whitespace().collect::<Vec<_>>().join(" "));
    format!("{}::{}", tool_name, canon)
}

const WINDOW: usize = 16;
/// Consultar el registro de un proceso que aún arranca da lo mismo varias veces sin ser un bucle.
const POLL_REPEATS: usize = 6;
/// Un bloqueo pesa como varias llamadas que no aportaron nada; al llegar al total, el bucle está demostrado.
const BLOCK_WEIGHT: usize = 5;
const STUCK_AT: usize = 20;
/// Consultas seguidas sin nada nuevo antes de decírselo al modelo; se repite cada tantas.
const NUDGE_EVERY: usize = 6;
/// Búsquedas seguidas sin nada nuevo tras las que no se hacen más: ya se avisó dos veces.
const SEARCHES_CLOSED_AT: usize = 12;
/// Veces que se abre una misma página web antes de sugerir cómo ir a lo que se busca; se repite cada tantas.
const SAME_PAGE: usize = 5;
/// Repeticiones inútiles de una consulta web antes de no hacerla más (la primera vez no cuenta).
const WEB_REPEATS: usize = 2;

/// Buscar o listar, también desde la consola. Leer un archivo no cuenta: puede hacer falta para escribir.
fn is_search(tool: &str, args: &Value) -> bool {
    static R: OnceLock<Regex> = OnceLock::new();
    match tool {
        "search_code" | "find_files" | "list_files" => true,
        "shell_exec" => {
            let re = R.get_or_init(|| Regex::new(r"(?i)^\s*(findstr|grep|rg|select-string|sls|dir|ls|gci|get-childitem|find|git\s+grep)\b").unwrap());
            args["command"].as_str().is_some_and(|c| re.is_match(c))
        }
        _ => false,
    }
}

/// Herramientas que solo miran: su valor está en las líneas que enseñan, no en cómo se pidieron.
fn is_lookup(tool: &str) -> bool {
    matches!(tool, "read_file" | "search_code" | "find_files" | "list_files" | "shell_exec" | "git_diff" | "web_rag")
}

/// La página que abre esta llamada a `web_rag`; `None` si es una búsqueda.
fn web_page(tool: &str, arguments: &str) -> Option<String> {
    let args: Value = serde_json::from_str(arguments).ok().filter(|_| tool == "web_rag")?;
    args["url"].as_str().map(str::trim).filter(|u| !u.is_empty()).map(str::to_string)
}

fn file_name(path: &str) -> String {
    path.replace('\\', "/").rsplit('/').next().unwrap_or("").trim().to_lowercase()
}

fn hash_of(parts: &[&str]) -> u64 {
    let mut h = DefaultHasher::new();
    parts.hash(&mut h);
    h.finish()
}

/// Separa `archivo:línea: texto` (búsquedas, `grep`, `findstr`) y quita la numeración de `read_file`.
fn split_location(line: &str) -> (Option<String>, &str) {
    static R: OnceLock<Regex> = OnceLock::new();
    let re = R.get_or_init(|| Regex::new(r"^\s*(?:\d+ \| ?|((?:[A-Za-z]:)?[^\s:|]+\.\w+):(?:\d+:)?)").unwrap());
    match re.captures(line) {
        Some(c) => (c.get(1).map(|m| file_name(m.as_str())), line[c[0].len()..].trim()),
        None => (None, line.trim()),
    }
}

/// Líneas que no informan de nada: avisos de búsqueda vacía y rótulos de la consola.
fn is_filler(line: &str) -> bool {
    line.is_empty()
        || ["Sin coincidencias", "[TOTAL EXACTO", "[LISTA INCOMPLETA", "[No se buscó", "Exit Code:", "STDOUT:", "STDERR:", "[Fuente:", "[Continúa:", "[Es un extracto"].iter().any(|p| line.starts_with(p))
}

struct Call {
    sig: String,
    result: Option<u64>,
    applied_edit: bool,
}

/// Huella de un resultado. Lo que tardó un comando cambia en cada ejecución y no es información nueva.
fn result_hash(text: &str) -> u64 {
    hash_of(&[&without_times(text)])
}

fn without_times(text: &str) -> std::borrow::Cow<'_, str> {
    static R: OnceLock<Regex> = OnceLock::new();
    let re = R.get_or_init(|| Regex::new(r"(?i)\b\d+(?:[.,]\d+)?\s?(?:ms|s|secs?|seconds|segundos)\b|\b\d{1,2}:\d{2}:\d{2}(?:[.,]\d+)?\b").unwrap());
    re.replace_all(text, "#")
}

/// Detector de bucles. No cuenta turnos ni opina sobre el ritmo del modelo: solo actúa cuando la misma
/// acción ya dio el mismo resultado.
/// - Bloquea la (`max_repeats`+1)-ésima llamada idéntica si las anteriores devolvieron lo mismo
///   (también en bucles alternados A-B-A-B).
/// - Reconoce las consultas distintas que no enseñan nada nuevo (buscar lo mismo con otras palabras,
///   releer): primero se lo dice al modelo y solo si insiste mucho da el bucle por demostrado.
/// - Un cambio de archivos olvida las lecturas: releer después de editar es legítimo. No olvida las
///   ediciones ya aplicadas: escribir una y otra vez lo mismo también es un bucle.
pub struct LoopGuard {
    recent: VecDeque<Call>,
    seen: HashSet<(String, u64)>,
    max_repeats: usize,
    /// Peso de lo hecho desde la última novedad.
    stale: usize,
    /// Líneas que este agente ya ha visto, vengan de la herramienta que vengan.
    lines: HashSet<u64>,
    /// Búsquedas sin nada nuevo y relecturas desde la última novedad.
    searched: Vec<String>,
    reread: Vec<String>,
    nudges: usize,
    /// Búsquedas sin nada nuevo desde la última novedad.
    empty: usize,
    /// Búsquedas sin una sola coincidencia desde el último avance, aunque entre medias se abran archivos.
    misses: usize,
    miss_nudges: usize,
    absent: Vec<String>,
    /// Veces que se abrió cada página web, y la que toca avisar.
    pages: HashMap<String, usize>,
    page_due: Option<(String, usize)>,
    /// Veces que una misma consulta web no enseñó nada nuevo. No se olvida al resumir el historial: internet
    /// no cambia entre medias, y olvidarlo deja repetirla hasta agotar el tiempo.
    web_repeats: HashMap<String, usize>,
}

impl LoopGuard {
    pub fn new(max_repeats: usize) -> Self {
        Self {
            recent: VecDeque::with_capacity(WINDOW),
            seen: HashSet::new(),
            max_repeats: max_repeats.max(1),
            stale: 0,
            lines: HashSet::new(),
            searched: Vec::new(),
            reread: Vec::new(),
            nudges: 0,
            empty: 0,
            misses: 0,
            miss_nudges: 0,
            absent: Vec::new(),
            pages: HashMap::new(),
            page_due: None,
            web_repeats: HashMap::new(),
        }
    }

    /// Registra una llamada y devuelve `Err(mensaje_correctivo)` si detecta un bucle.
    pub fn check_call(&mut self, tool_name: &str, arguments: &str) -> Result<(), String> {
        if self.empty >= SEARCHES_CLOSED_AT && is_search(tool_name, &serde_json::from_str(arguments).unwrap_or_default()) {
            self.stale += BLOCK_WEIGHT;
            return Err(format!(
                "[BÚSQUEDAS CERRADAS]: {} búsquedas seguidas no encontraron nada nuevo; esta no se hizo. Responde o escribe con lo que ya sabes, y di que lo que falta no aparece en el proyecto.",
                self.empty
            ));
        }
        let sig = signature(tool_name, arguments);
        if self.web_repeats.get(&sig).is_some_and(|n| *n >= WEB_REPEATS) {
            self.stale += BLOCK_WEIGHT;
            return Err("[YA CONSULTADO]: esta misma consulta web ya se hizo varias veces y no enseña nada nuevo; no se repitió. Contesta con lo que ya sabes. Si lo que te preguntan no salió en las páginas que abriste, la respuesta es que no existe o no se encontró: dilo y cita dónde miraste.".into());
        }
        let limit = if tool_name == "bg_logs" { POLL_REPEATS } else { self.max_repeats };
        let results: Vec<Option<u64>> = self.recent.iter().rev().filter(|c| c.sig == sig).map(|c| c.result).take(limit).collect();
        if results.len() == limit && results.iter().all(|r| *r == results[0]) {
            self.stale += BLOCK_WEIGHT;
            return Err(format!(
                "[LOOP GUARD BLOQUEADO]: ya hiciste `{}` con estos mismos argumentos {} veces y el resultado fue el mismo; no se repitió. \
                 Usa lo que ya devolvió, prueba otra cosa o, si no puedes avanzar, entrega tu reporte diciendo qué falta.",
                tool_name, limit
            ));
        }
        if self.recent.len() == WINDOW {
            self.recent.pop_front();
        }
        self.recent.push_back(Call { sig, result: None, applied_edit: false });
        Ok(())
    }

    /// Anota qué devolvió la última llamada con estos argumentos.
    pub fn note_result(&mut self, tool_name: &str, arguments: &str, text: &str, ok: bool) {
        let sig = signature(tool_name, arguments);
        let hash = result_hash(text);
        if let Some(c) = self.recent.iter_mut().rev().find(|c| c.sig == sig) {
            c.result = Some(hash);
            c.applied_edit = ok && crate::tools::is_edit_tool(tool_name);
        }
        let first_time = self.seen.insert((sig, hash));
        if let Some(url) = web_page(tool_name, arguments).filter(|_| ok) {
            let n = self.pages.entry(crate::tools::web_pages::same_page(&url)).or_default();
            *n += 1;
            self.page_due = (*n % SAME_PAGE == 0).then_some((url, *n));
        }
        let news = if tool_name == "web_rag" && !ok {
            // Que otra dirección falle no enseña nada, aunque cada error diga un nombre distinto
            false
        } else if is_lookup(tool_name) {
            self.learn(tool_name, arguments, text)
        } else {
            // Una edición que no se aplicó no es un avance aunque cada intento sea distinto
            first_time && (ok || !crate::tools::is_edit_tool(tool_name))
        };
        if let Some(q) = crate::tools::no_match(tool_name, arguments, text) {
            self.misses += 1;
            if !self.absent.contains(&q) {
                self.absent.push(q);
            }
        }
        if news {
            let kept = (self.misses, self.miss_nudges, std::mem::take(&mut self.absent));
            self.note_progress();
            if is_lookup(tool_name) {
                (self.misses, self.miss_nudges, self.absent) = kept;
            }
            return;
        }
        self.stale += 1;
        if tool_name == "web_rag" {
            *self.web_repeats.entry(signature(tool_name, arguments)).or_default() += 1;
        }
        let args: Value = serde_json::from_str(arguments).unwrap_or_default();
        self.empty += usize::from(is_search(tool_name, &args));
        let (list, key) = match tool_name {
            "read_file" => (&mut self.reread, "path"),
            "web_rag" if web_page(tool_name, arguments).is_some() => (&mut self.reread, "url"),
            _ => (&mut self.searched, "query"),
        };
        let what = [key, "pattern", "command"].iter().find_map(|k| args[*k].as_str()).unwrap_or("");
        let what: String = what.chars().take(50).collect();
        if !what.is_empty() && !list.contains(&what) {
            list.push(what);
        }
    }

    /// Guarda las líneas de una consulta; `true` si alguna no se había visto.
    fn learn(&mut self, tool: &str, arguments: &str, text: &str) -> bool {
        let args: Value = serde_json::from_str(arguments).unwrap_or_default();
        let page = web_page(tool, arguments);
        // De una lista de resultados, lo nuevo son las páginas: los resúmenes cambian con cada consulta
        let results = tool == "web_rag" && page.is_none();
        let opened = args["path"].as_str().filter(|_| tool == "read_file").map(file_name).or(page.map(|p| crate::tools::web_pages::same_page(&p)));
        // Abrir un archivo por primera vez es una novedad aunque repita el contenido de otro
        let mut news = opened.as_ref().is_some_and(|f| self.lines.insert(hash_of(&["abierto", f])));
        for raw in without_times(text).lines() {
            let (found_in, line) = split_location(raw);
            if is_filler(line) || (results && !line.starts_with("- URL:")) {
                continue;
            }
            let anywhere = self.lines.insert(hash_of(&[line]));
            news |= match opened.as_ref().or(found_in.as_ref()) {
                Some(f) => self.lines.insert(hash_of(&[f, line])),
                None => anywhere,
            };
        }
        news
    }

    /// Aviso para el modelo cuando lleva varias consultas sin averiguar nada nuevo.
    pub fn nudge(&mut self) -> Option<String> {
        if let Some((url, n)) = self.page_due.take() {
            return Some(format!(
                "[MISMA PÁGINA]: has abierto {} veces {}. Para ir a lo que buscas, pide `url` y `query` juntos: devuelve solo los tramos que hablan de ello. Si ya tienes el dato, o no está ahí, sigue con la tarea.",
                n, url
            ));
        }
        let missed = self.misses / NUDGE_EVERY > self.miss_nudges;
        self.miss_nudges = self.misses / NUDGE_EVERY;
        if self.stale / NUDGE_EVERY <= self.nudges {
            // Ya buscó lo mismo de muchas formas: que no aparezca es la respuesta
            return missed.then(|| {
                let all = self.absent.iter().rev().take(10).map(|s| format!("«{}»", s)).collect::<Vec<_>>().join(", ");
                format!("[NO APARECE EN EL PROYECTO]: {}. Si es lo que te preguntan, la respuesta es que no existe: dilo así e indica dónde miraste. Si ya tienes el resto, contesta.", all)
            });
        }
        self.nudges = self.stale / NUDGE_EVERY;
        let list = |v: &[String]| v.iter().rev().take(6).map(|s| format!("«{}»", s)).collect::<Vec<_>>().join(", ");
        let mut t = String::from("[SIN NOVEDADES]: tus últimas consultas no enseñaron nada que no hubieras visto ya.");
        if !self.searched.is_empty() {
            t.push_str(&format!(
                " Buscaste {}. Si lo que buscas sigue sin aparecer, da por hecho que no está: dilo así en tu respuesta e indica dónde miraste.",
                list(&self.searched)
            ));
        }
        if !self.reread.is_empty() {
            t.push_str(&format!(
                " Volviste a leer {}. Si no te cabe todo a la vez, trabaja por partes: lee un archivo, escribe enseguida lo que salga de él y pasa al siguiente.",
                list(&self.reread)
            ));
        }
        t.push_str(" Si ya tienes lo necesario, termina.");
        Some(t)
    }

    /// Hubo un avance que no pasa por `note_result` (un subagente terminó su encargo).
    pub fn note_progress(&mut self) {
        (self.stale, self.nudges, self.empty) = (0, 0, 0);
        self.searched.clear();
        self.reread.clear();
        (self.misses, self.miss_nudges) = (0, 0);
        self.absent.clear();
    }

    /// El agente sigue insistiendo sin obtener nada nuevo: seguir no va a cambiar el resultado.
    pub fn is_stuck(&self) -> bool {
        self.stale >= STUCK_AT
    }

    /// El estado del workspace cambió: las lecturas previas ya no son redundantes.
    pub fn note_mutation(&mut self) {
        self.pages.clear();
        self.recent.retain(|c| c.applied_edit);
    }

    /// Un comando de shell pudo cambiar archivos, pero repetir el mismo comando sigue siendo un bucle.
    pub fn note_shell(&mut self) {
        self.recent.retain(|c| c.applied_edit || c.sig.starts_with("shell_exec::"));
    }

    /// El historial se resumió: volver a leer lo que ya no está en el contexto es necesario.
    pub fn note_compaction(&mut self) {
        self.note_shell();
    }

    /// Hubo resultados que no llegaron a entregarse: volver a pedirlos no es dar vueltas.
    pub fn forget_results(&mut self) {
        self.seen.clear();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn guard_blocks_consecutive_and_resets_after_mutation() {
        let mut g = LoopGuard::new(2);
        assert!(g.check_call("read_file", r#"{"path":"a"}"#).is_ok());
        assert!(g.check_call("read_file", r#"{ "path" : "a" }"#).is_ok());
        assert!(g.check_call("read_file", r#"{"path":"a"}"#).is_err());
        g.note_mutation();
        assert!(g.check_call("read_file", r#"{"path":"a"}"#).is_ok());
    }

    #[test]
    fn the_same_web_query_is_closed_even_if_the_history_was_summarised() {
        let (q, page) = (r#"{"query":"rustlings export"}"#, r#"{"url":"https://a.dev"}"#);
        let mut g = LoopGuard::new(2);
        let ask = |g: &mut LoopGuard, args: &str, out: &str| {
            let r = g.check_call("web_rag", args);
            if r.is_ok() {
                g.note_result("web_rag", args, out, true);
            }
            g.note_compaction();
            r
        };
        for _ in 0..3 {
            assert!(ask(&mut g, q, "- URL: https://a.dev").is_ok());
            assert!(ask(&mut g, page, "uso: init, run").is_ok());
        }
        assert!(ask(&mut g, q, "").unwrap_err().contains("[YA CONSULTADO]"));
        assert!(ask(&mut g, page, "").is_err());
        assert!(ask(&mut g, r#"{"query":"otra cosa"}"#, "- URL: https://b.dev").is_ok(), "buscar otra cosa sigue abierto");
    }

    #[test]
    fn same_shell_command_is_a_loop_until_a_file_changes() {
        let mut g = LoopGuard::new(2);
        let c = r#"{"command":"cargo test"}"#;
        for _ in 0..2 {
            assert!(g.check_call("shell_exec", c).is_ok());
            g.note_shell();
        }
        assert!(g.check_call("shell_exec", c).is_err());
        g.note_mutation();
        assert!(g.check_call("shell_exec", c).is_ok());
    }

    #[test]
    fn guard_detects_alternating_loops_in_window() {
        let mut g = LoopGuard::new(2);
        let a = r#"{"query":"x"}"#;
        let b = r#"{"path":"y"}"#;
        assert!(g.check_call("search_code", a).is_ok());
        assert!(g.check_call("read_file", b).is_ok());
        assert!(g.check_call("search_code", a).is_ok());
        assert!(g.check_call("read_file", b).is_ok());
        assert!(g.check_call("search_code", a).is_err());
    }

    #[test]
    fn only_a_repeated_result_is_a_loop() {
        let c = r#"{"command":"cargo test"}"#;
        // Cada intento da algo distinto: no hay bucle aunque la llamada sea idéntica
        let mut g = LoopGuard::new(2);
        for i in 0..6 {
            assert!(g.check_call("shell_exec", c).is_ok(), "intento {}", i);
            g.note_result("shell_exec", c, &format!("{} tests fallan", 6 - i), true);
        }
        // Solo cambia lo que tardó: es el mismo resultado
        let mut g = LoopGuard::new(2);
        for t in ["0.31s", "0.42s"] {
            assert!(g.check_call("shell_exec", c).is_ok());
            g.note_result("shell_exec", c, &format!("FAILED; finished in {}", t), false);
        }
        assert!(g.check_call("shell_exec", c).is_err());
    }

    #[test]
    fn rewriting_the_same_content_is_a_loop_and_ends_up_stuck() {
        let (w, r) = (r#"{"path":"a","content":"x"}"#, r#"{"path":"a"}"#);
        let mut g = LoopGuard::new(2);
        let mut rounds = 0;
        while !g.is_stuck() {
            rounds += 1;
            assert!(rounds < 12, "el bucle no se detecta");
            if g.check_call("write_file", w).is_ok() {
                g.note_result("write_file", w, "escrito", true);
                g.note_mutation();
            }
            if g.check_call("read_file", r).is_ok() {
                g.note_result("read_file", r, "x", true);
            }
        }
        // Una novedad basta para seguir
        g.note_result("read_file", r#"{"path":"b"}"#, "otra cosa", true);
        assert!(!g.is_stuck());
    }

    #[test]
    fn searching_the_same_thing_with_other_words_is_not_progress() {
        let mut g = LoopGuard::new(2);
        let mut run = |tool: &str, args: Value, text: &str| {
            let a = args.to_string();
            assert!(g.check_call(tool, &a).is_ok());
            g.note_result(tool, &a, text, true);
            (g.nudge(), g.is_stuck())
        };
        let q = |s: &str| serde_json::json!({ "query": s });
        assert!(run("read_file", serde_json::json!({ "path": "src/config.js" }), "   1 | export const PUERTO = 8127;\n   2 | export const X = 1;").0.is_none());
        // Sin resultados, o con líneas que ya leyó: no aprende nada
        for (tool, args, text) in [
            ("search_code", q("timeout"), "Sin coincidencias para 'timeout'"),
            ("search_code", q("PUERTO"), "src/config.js:1: export const PUERTO = 8127;"),
            ("search_code", q("espera"), "Sin coincidencias para 'espera'"),
            ("shell_exec", serde_json::json!({ "command": "findstr /s PUERTO *" }), "Exit Code: 0\nSTDOUT:\nsrc\\config.js:export const PUERTO = 8127;\nSTDERR:"),
            ("shell_exec", serde_json::json!({ "command": "findstr /s conn *" }), "Exit Code: 1\nSTDOUT:\n\nSTDERR:\n"),
        ] {
            assert_eq!(run(tool, args, text), (None, false));
        }
        let (nudge, stuck) = run("search_code", q("conexión"), "Sin coincidencias para 'conexión'");
        let nudge = nudge.unwrap();
        assert!(nudge.contains("«conexión», ") && nudge.contains("«timeout»") && !nudge.contains("Volviste") && !stuck);
        // Encontrar algo nuevo lo pone todo a cero
        assert_eq!(run("search_code", q("net"), "tests/a.js:2: net.connect(1)"), (None, false));
        for n in 0..SEARCHES_CLOSED_AT {
            assert!(!run("search_code", q(&format!("otra {}", n)), "Sin coincidencias para 'x'").1);
        }
        // Se cierran las búsquedas, no el trabajo: leer, probar y escribir siguen abiertos
        let dir = r#"{"command":"dir /s"}"#;
        assert!(g.check_call("search_code", r#"{"query":"mas"}"#).unwrap_err().starts_with("[BÚSQUEDAS CERRADAS]"));
        assert!(g.check_call("shell_exec", r#"{"command":"npm test"}"#).is_ok() && g.check_call("read_file", r#"{"path":"b"}"#).is_ok());
        assert!(!g.is_stuck() && g.check_call("shell_exec", dir).is_err() && g.is_stuck());
        g.note_result("write_file", r#"{"path":"c","content":"x"}"#, "[OK]", true);
        assert!(!g.is_stuck() && g.check_call("shell_exec", dir).is_ok());
    }

    #[test]
    fn rereading_everything_again_and_again_gets_advice() {
        let mut g = LoopGuard::new(2);
        let mut advice = None;
        for round in 0..2 {
            for i in 0..8 {
                let a = format!(r#"{{"path":"m{}.js"}}"#, i);
                assert!(g.check_call("read_file", &a).is_ok());
                g.note_result("read_file", &a, &format!("   1 | class M{} {{}}", i), true);
                advice = advice.or(g.nudge());
                assert!(round > 0 || advice.is_none());
            }
            g.note_compaction();
        }
        assert!(advice.unwrap().contains("trabaja por partes") && !g.is_stuck());
        // Editar de verdad es avanzar; fallar la edición, no
        let e = |s: &str| format!(r#"{{"path":"a","search":"{}"}}"#, s);
        g.note_result("apply_diff", &e("a"), "[ERROR apply_diff]", false);
        assert!(g.stale > 8);
        g.note_result("apply_diff", &e("b"), "[OK]", true);
        assert_eq!(g.stale, 0);
    }

    #[test]
    fn the_web_follows_the_same_rules_as_the_project() {
        let mut g = LoopGuard::new(2);
        let mut run = |args: Value, out: &str, ok: bool| {
            g.note_result("web_rag", &args.to_string(), out, ok);
            (g.nudge(), g.is_stuck())
        };
        // Leer un manual largo por partes es trabajo de verdad: se sugiere un atajo, nada más
        for n in 1..=12 {
            let (said, stuck) = run(serde_json::json!({ "url": "https://a.dev/manual", "page": n }), &format!("[Fuente: https://a.dev/manual | parte {n}/12]\ncapítulo {n}"), true);
            assert_eq!(said.is_some_and(|t| t.contains("[MISMA PÁGINA]") && t.contains("`query`")), n % SAME_PAGE == 0, "{n}");
            assert!(!stuck);
        }
        // Buscar lo mismo con otras palabras trae las mismas páginas con otro resumen
        let found = |n: usize| format!("🔍 [5 resultados para `q{n}`]\n1. **A**\n   - URL: https://a.dev/1\n   - Resumen: tramo {n}");
        let said: Vec<String> = (0..7).filter_map(|n| run(serde_json::json!({ "query": format!("q{n}") }), &found(n), true).0).collect();
        assert!(said.len() == 1 && said[0].contains("[SIN NOVEDADES]") && said[0].contains("«q3»"), "{:?}", said);
        let (said, _) = run(serde_json::json!({ "query": "otra cosa" }), "   - URL: https://b.dev/nueva", true);
        assert!(said.is_none());
    }

    #[test]
    fn a_long_task_that_keeps_learning_is_never_stopped() {
        let mut g = LoopGuard::new(2);
        for i in 0..300 {
            let a = format!(r#"{{"path":"f{}"}}"#, i);
            assert!(g.check_call("read_file", &a).is_ok());
            g.note_result("read_file", &a, "mismo texto en todos", true);
            assert!(!g.is_stuck());
        }
    }

    #[test]
    fn a_json_file_written_through_xml_stays_as_text() {
        let body = "{\n  \"name\": \"app\",\n  \"private\": true\n}";
        let xml = format!(
            "<function=write_file>\n<parameter=path>\npackage.json\n</parameter>\n<parameter=content>\n{}\n</parameter>\n</function>",
            body
        );
        let calls = extract_tolerant_tool_calls(&xml, &[], &["write_file".to_string()]);
        let v: Value = serde_json::from_str(&calls[0].function.arguments).unwrap();
        assert_eq!(v["content"], body);
    }

    #[test]
    fn tolerant_parser_formats_and_allowlist() {
        let allowed = vec!["read_file".to_string()];
        let tag = r#"<tool_call>{"name":"read_file","arguments":{"path":"a.rs"}}</tool_call>"#;
        let c = extract_tolerant_tool_calls(tag, &[], &allowed);
        assert_eq!(c.len(), 1);
        assert_eq!(c[0].function.name, "read_file");

        let xml = "<function=read_file>\n<parameter=path>\nsrc/main.rs\n</parameter>\n<parameter=end_line>\n40\n</parameter>\n</function>";
        let c = extract_tolerant_tool_calls(xml, &[], &allowed);
        assert_eq!(c.len(), 1);
        let args: Value = serde_json::from_str(&c[0].function.arguments).unwrap();
        assert_eq!(args["path"], "src/main.rs");
        assert_eq!(args["end_line"], 40);

        // Un ejemplo JSON en una respuesta final NO debe ejecutarse si no es una tool permitida
        let example = "Ejemplo de payload:\n```json\n{\"name\": \"Juan\", \"args\": {}}\n```";
        assert!(extract_tolerant_tool_calls(example, &[], &allowed).is_empty());
        let fenced = "```json\n{\"name\": \"read_file\", \"arguments\": {\"path\": \"x\"}}\n```";
        assert_eq!(extract_tolerant_tool_calls(fenced, &[], &allowed).len(), 1);

        // IDs únicos entre llamadas
        let a = extract_tolerant_tool_calls(tag, &[], &allowed);
        let b = extract_tolerant_tool_calls(tag, &[], &allowed);
        assert_ne!(a[0].id, b[0].id);
    }

    #[test]
    fn repairs_small_model_json_without_completing_truncation() {
        // Salto de línea crudo + escape inválido de regex + coma final
        let raw = "{\"path\": \"a.go\", \"search\": \"func x() {\n\treturn \\d\n}\", }";
        let v = repair_json(raw).expect("reparable");
        assert_eq!(v["search"], "func x() {\n\treturn \\d\n}");
        // `\'` → `'`
        let v = repair_json(r#"{"q": "it\'s"}"#).unwrap();
        assert_eq!(v["q"], "it's");
        // Truncado: no se inventa el cierre
        assert!(repair_json(r#"{"path": "a.rs", "content": "fn main() {"#).is_none());
        assert!(repair_json(r#"{"path": "a.rs""#).is_none());
    }

    #[test]
    fn native_tool_args_are_repaired_and_take_priority() {
        let allowed = vec!["read_file".to_string()];
        let native = ToolCall {
            id: "c1".into(),
            call_type: "function".into(),
            function: FunctionCall { name: "read_file".into(), arguments: "{\"path\": \"a\nb\",}".into() },
        };
        // El contenido trae otra llamada en texto: la nativa gana
        let content = r#"<tool_call>{"name":"read_file","arguments":{"path":"otro"}}</tool_call>"#;
        let out = extract_tolerant_tool_calls(content, &[native], &allowed);
        assert_eq!(out.len(), 1);
        let args: Value = serde_json::from_str(&out[0].function.arguments).unwrap();
        assert_eq!(args["path"], "a\nb");
    }

    #[test]
    fn bare_json_and_broken_tags_are_recovered_or_flagged() {
        let allowed = vec!["read_file".to_string(), "apply_diff".to_string()];
        // JSON suelto como respuesta completa
        let bare = r#"{"name": "read_file", "arguments": {"path": "main.go"}}"#;
        let c = extract_tolerant_tool_calls(bare, &[], &allowed);
        assert_eq!(c.len(), 1);
        // JSON suelto de una tool NO permitida no se ejecuta
        assert!(extract_tolerant_tool_calls(r#"{"name": "shell_exec", "arguments": {}}"#, &[], &allowed).is_empty());
        // <tool_call> con salto de línea crudo dentro del string: se repara
        let tag = "<tool_call>{\"name\":\"apply_diff\",\"arguments\":{\"path\":\"a.go\",\"search\":\"x\n\ty\"}}</tool_call>";
        assert_eq!(extract_tolerant_tool_calls(tag, &[], &allowed).len(), 1);
        // Truncado e irreparable → no hay llamada, pero sí aviso para pedir reintento
        let broken = r#"<tool_call>{"name":"apply_diff","arguments":{"path":"a.go","search":"x"#;
        assert!(extract_tolerant_tool_calls(broken, &[], &allowed).is_empty());
        let hint = malformed_tool_call_hint(broken, &allowed).expect("aviso");
        assert!(hint.contains("apply_diff"));
        // Una respuesta final normal no dispara el aviso
        assert!(malformed_tool_call_hint("Listo: corregí el bug en main.go.", &allowed).is_none());
        // Un JSON de ejemplo con un `name` que no es tool tampoco
        assert!(malformed_tool_call_hint(r#"Ejemplo: {"name": "Juan"}"#, &allowed).is_none());
    }

    #[test]
    fn a_call_with_tags_is_read_whole_or_not_at_all() {
        let read = |t: &str| extract_tolerant_tool_calls(t, &[], &[]).into_iter().next().map(|c| c.function.arguments);
        let want = Some(r#"{"command":"ls | sort"}"#.to_string());
        assert_eq!(read("<function=shell_exec>\n<parameter=command>ls | sort</parameter>\n</function>"), want);
        assert_eq!(read("<function=shell_exec>\n<parameter=command>ls | sort\n</function>"), want, "falta cerrar el parámetro");
        assert_eq!(read("<function=shell_exec>\n<parameter=command>ls | sort</parameter>\n"), want, "falta cerrar la función");
        assert_eq!(read("<function=list_files>"), Some("{}".into()));
        // Cortada o en otro formato: antes se ejecutaba vacía y se perdía lo escrito
        for bad in ["<function=write_file>\n<parameter=path>a.js</parameter>\n<parameter=content>x", "<function=shell_exec>\n<command>ls</command>\n</function>", "<function=shell_exec>\nls\n</function>"] {
            assert!(read(bad).is_none(), "{bad}");
            assert!(malformed_tool_call_hint(bad, &[]).is_some());
        }
    }

    #[test]
    fn a_call_to_finish_is_the_answer() {
        let allowed = vec!["read_file".to_string()];
        let ask = |t: &str| closing_answer(t, &extract_tolerant_tool_calls(t, &[], &allowed), &allowed);
        assert_eq!(ask("Listo.\n<function=finish>\n<parameter=response>Son 31 errores en total.</parameter>\n</function>").as_deref(), Some("Son 31 errores en total."));
        assert_eq!(ask("Son 31 errores y la zona es norte.\n<function=submit>\n</function>").as_deref(), Some("Son 31 errores y la zona es norte."));
        assert!(ask("<function=finish>\n</function>").is_none());
        assert!(ask("<function=read_file>\n<parameter=path>a</parameter>\n</function>").is_none());
    }

    #[test]
    fn many_searches_without_a_match_are_an_answer_even_between_readings() {
        let mut g = LoopGuard::new(2);
        let mut notes = Vec::new();
        for i in 0..6 {
            let q = format!(r#"{{"query":"termino {}"}}"#, i);
            g.note_result("search_code", &q, &format!("Sin coincidencias para 'termino {}'", i), true);
            notes.extend(g.nudge());
            g.note_result("read_file", &format!(r#"{{"path":"f{}.js"}}"#, i), &format!("contenido distinto número {}", i), true);
            notes.extend(g.nudge());
        }
        assert_eq!(notes.len(), 1, "{:?}", notes);
        assert!(notes[0].starts_with("[NO APARECE") && notes[0].contains("«termino 0»") && notes[0].contains("«termino 5»"));
        // Solo avisa: buscar sigue abierto
        assert!(g.check_call("search_code", r#"{"query":"otra"}"#).is_ok());
        g.note_result("write_file", r#"{"path":"c","content":"x"}"#, "[OK]", true);
        assert_eq!((g.misses, g.absent.len()), (0, 0));
    }
}
