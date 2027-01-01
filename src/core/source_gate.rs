//! Compuerta de fuentes: si el encargo pide basarse en un archivo («lee README.md y…»), ningún
//! agente escribe hasta que alguno lo haya leído. Lo decide el harness, no el modelo, así que vale
//! igual para uno de 2B que para uno grande que «ya sabe» lo que pone y se lo inventa.
//!
//! Es deliberadamente conservadora: solo actúa si el texto expresa intención de lectura y cita un
//! archivo que existe (o tiene un equivalente claro, p. ej. `README.md` → `README.es.md`), y cede
//! tras [`MAX_BLOCKS`] bloqueos para no atascar a un modelo que no consigue cumplirla.

use regex::Regex;
use serde_json::Value;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

const MAX_BLOCKS: usize = 2;
const MAX_SOURCES: usize = 4;

#[derive(Debug, Clone)]
struct Source {
    /// Nombre tal como lo escribió el usuario.
    cited: String,
    /// Ruta real relativa al workspace, con `/`.
    path: String,
    read: bool,
}

#[derive(Default)]
struct State {
    sources: Vec<Source>,
    blocks: usize,
    written_unread: bool,
    pages: Vec<PathBuf>,
    /// Archivos que algún agente leyó o escribió en esta petición.
    seen: Vec<PathBuf>,
    /// Lo que la petición da por existente y el programa no encontró en el proyecto.
    absent: Vec<String>,
    premise_blocks: usize,
    /// Archivos escritos sobre algo que no existía.
    unfounded: Vec<String>,
}

/// Lo que comparten todos los agentes de una petición: el texto del usuario, sus fuentes y el tiempo.
pub struct SourceGate {
    state: Mutex<State>,
    request: String,
    /// Archivos citados que no existen, cada uno con los que hay en su carpeta.
    missing: Vec<(String, Vec<String>)>,
    closes_at: Option<Instant>,
    ends_at: Option<Instant>,
}

fn re_intent() -> &'static Regex {
    static R: OnceLock<Regex> = OnceLock::new();
    R.get_or_init(|| {
        Regex::new(
            r"(?i)\b(lee|leer|lees|leas|leed|lean|leyendo|léelo|léela|según|segun|basado|basada|basándote|basandote|básate|basate|consulta|revisa|resume|resumen|a partir de|read|reading|based on|according to|using|summari[sz]e|from)\b",
        )
        .unwrap()
    })
}

fn re_file() -> &'static Regex {
    static R: OnceLock<Regex> = OnceLock::new();
    R.get_or_init(|| Regex::new(r"(?i)[\w./\\-]*\w\.[a-z][a-z0-9]{0,7}\b|\breadme\b").unwrap())
}

/// La petición habla de algo que ya debería estar: documentarlo, explicarlo, «añadimos…».
fn re_asserts() -> &'static Regex {
    static R: OnceLock<Regex> = OnceLock::new();
    R.get_or_init(|| {
        Regex::new(
            r"(?i)\b(document(a|ar|e|en|ación)?|expl[ií]ca\w*|explain|descr[ií]b\w*|c[oó]mo (se )?(usa|funciona|configura|activa)\w*|para qu[eé] sirven?|qu[eé] (hace|significa|valores|opciones)n?|how (to use|does|do)|what (does|is|values)|(añadi|agrega|implementa|incorpora|inclui)(mos|ste|eron|ron)|we added|ya (existe|tiene|hay|está))\b",
        )
        .unwrap()
    })
}

/// Nombres propios de la petición que se pueden buscar: `código`, `--opciones`, identificadores y
/// palabras con mayúscula que no abren frase.
fn checkable_terms(text: &str) -> Vec<String> {
    static R: OnceLock<Regex> = OnceLock::new();
    let re = R.get_or_init(|| Regex::new(r"`([^`\n]{3,40})`|(--[a-z][a-z0-9-]{2,})|([\p{L}_][\p{L}\p{N}_-]*[\p{L}\p{N}])").unwrap());
    // Formatos, lenguajes y sistemas: describen cómo se entrega o dónde corre, no una función del proyecto
    const COMMON: &[&str] = &[
        "markdown", "html", "css", "json", "yaml", "toml", "readme", "español", "inglés", "english", "spanish", "git", "github", "windows",
        "linux", "macos", "javascript", "typescript", "python", "rust", "node", "npm", "api", "url", "cli", "sql", "utf-8", "ascii",
    ];
    let clean = re_url().replace_all(text, " ");
    let clean = re_file().replace_all(&clean, " x ");
    let mut out: Vec<String> = Vec::new();
    for c in re.captures_iter(&clean) {
        let explicit = c.get(1).or(c.get(2));
        let m = explicit.or(c.get(3)).unwrap();
        let t = m.as_str().trim();
        let opens = clean[..m.start()].trim_end().chars().last().is_none_or(|p| ".!?¿¡:;«\"-•*".contains(p));
        let inner_caps = t.chars().skip(1).any(char::is_uppercase);
        let named = (t.contains('_') || inner_caps || (t.starts_with(char::is_uppercase) && !opens)) && t.chars().count() >= 3;
        let known = COMMON.contains(&t.to_lowercase().as_str());
        if (explicit.is_some() || named) && !known && !out.iter().any(|o| o.eq_ignore_ascii_case(t)) {
            out.push(t.to_string());
        }
    }
    out.truncate(6);
    out
}

fn re_url() -> &'static Regex {
    static R: OnceLock<Regex> = OnceLock::new();
    R.get_or_init(|| Regex::new(r"(?i)\b[a-z][a-z0-9+.-]*://\S+").unwrap())
}

fn norm(p: &str) -> String {
    let p = p.trim().replace('\\', "/");
    p.trim_start_matches("./").to_lowercase()
}

/// Archivo del workspace al que se refiere `cited`: él mismo o, si no existe, una variante con el
/// mismo nombre base y extensión en la misma carpeta (`README.es.md`, `readme.md`).
fn resolve_source(workspace: &Path, cited: &str) -> Option<String> {
    let root = workspace.canonicalize().ok()?;
    let rel = |p: PathBuf| -> Option<String> {
        let c = p.canonicalize().ok()?;
        Some(c.strip_prefix(&root).ok()?.to_string_lossy().replace('\\', "/"))
    };
    let unified = cited.replace('\\', "/");
    let exact = workspace.join(&unified);
    if exact.is_file() {
        return rel(exact);
    }
    let name = exact.file_name()?.to_string_lossy().to_lowercase();
    let (stem, ext) = match name.rsplit_once('.') {
        Some((s, e)) => (s.to_string(), Some(e.to_string())),
        None => (name, None),
    };
    let mut found: Vec<PathBuf> = std::fs::read_dir(exact.parent()?)
        .ok()?
        .flatten()
        .map(|e| e.path())
        .filter(|p| p.is_file())
        .filter(|p| {
            let n = p.file_name().map(|n| n.to_string_lossy().to_lowercase()).unwrap_or_default();
            let same_stem = n.split('.').next() == Some(stem.as_str());
            same_stem && ext.as_ref().is_none_or(|e| n.ends_with(&format!(".{}", e)))
        })
        .collect();
    found.sort_by_key(|p| (p.as_os_str().len(), p.clone()));
    rel(found.into_iter().next()?)
}

/// `true` si parece la ruta de un archivo y no el nombre de una tecnología (`Node.js`) o un dominio.
fn looks_like_path(cited: &str) -> bool {
    const PLAIN: &[&str] = &["md", "txt", "json", "jsonl", "csv", "tsv", "yaml", "yml", "toml", "xml", "html", "css", "sql", "log", "ini", "rs", "py", "ts", "tsx", "go", "java", "cs", "sh", "ps1", "docx", "xlsx", "xls", "pptx", "pdf", "odt", "ods", "odp", "ipynb"];
    const CODE: &[&str] = &["js", "jsx", "mjs", "c", "h", "cpp", "php", "rb", "vue", "svelte"];
    let ext = cited.rsplit_once('.').map(|(_, e)| e.to_lowercase()).unwrap_or_default();
    PLAIN.contains(&ext.as_str()) || (CODE.contains(&ext.as_str()) && cited.contains(['/', '\\']))
}

/// Hasta seis archivos de la carpeta donde debería estar `cited` (o de la raíz si no existe).
fn neighbours(workspace: &Path, cited: &str) -> Vec<String> {
    let unified = cited.replace('\\', "/");
    let sub = unified.rsplit_once('/').map_or("", |(d, _)| d);
    let inside = |p: &Path| p.canonicalize().ok().zip(workspace.canonicalize().ok()).is_some_and(|(d, w)| d.starts_with(w));
    let dir = Some(workspace.join(sub)).filter(|d| d.is_dir() && inside(d));
    let prefix = if dir.is_some() && !sub.is_empty() { format!("{}/", sub.trim_start_matches("./")) } else { String::new() };
    let mut names: Vec<String> = std::fs::read_dir(dir.unwrap_or_else(|| workspace.to_path_buf()))
        .into_iter()
        .flatten()
        .flatten()
        .filter(|e| e.path().is_file())
        .map(|e| e.file_name().to_string_lossy().to_string())
        .filter(|n| !n.starts_with('.'))
        .map(|n| format!("{}{}", prefix, n))
        .collect();
    names.sort();
    names.truncate(6);
    names
}

impl SourceGate {
    pub fn from_request(workspace: &Path, text: &str) -> Self {
        let mut sources: Vec<Source> = Vec::new();
        let mut missing: Vec<(String, Vec<String>)> = Vec::new();
        if re_intent().is_match(text) {
            let clean = re_url().replace_all(text, " ");
            for m in re_file().find_iter(&clean) {
                let cited = m.as_str().to_string();
                if let Some(path) = resolve_source(workspace, &cited) {
                    if !sources.iter().any(|s| s.path == path) {
                        sources.push(Source { cited, path, read: false });
                    }
                } else if missing.len() < 3 && looks_like_path(&cited) && !missing.iter().any(|(c, _)| *c == cited) {
                    let near = neighbours(workspace, &cited);
                    missing.push((cited, near));
                }
                if sources.len() == MAX_SOURCES {
                    break;
                }
            }
        }
        Self {
            state: Mutex::new(State { sources, ..Default::default() }),
            request: text.trim().to_string(),
            missing,
            closes_at: None,
            ends_at: None,
        }
    }

    /// Busca en el proyecto lo que la petición da por existente. Lo hace el programa: un modelo pequeño
    /// a menudo no lo busca o, si no lo encuentra, supone que se lo están pidiendo.
    pub async fn check_premise(&self, workspace: &Path) {
        if !re_asserts().is_match(&self.request) {
            return;
        }
        let (ws, terms) = (workspace.to_path_buf(), checkable_terms(&self.request));
        let search = tokio::task::spawn_blocking(move || terms.into_iter().filter(|t| crate::tools::absent_from_project(&ws, t)).collect::<Vec<_>>());
        // En un proyecto enorme no se retrasa la petición: sin resultado no se afirma nada
        if let Ok(Ok(absent)) = tokio::time::timeout(Duration::from_secs(5), search).await {
            self.state.lock().unwrap().absent = absent;
        }
    }

    pub fn absent_note(&self) -> Option<String> {
        let st = self.state.lock().unwrap();
        (!st.absent.is_empty()).then(|| {
            format!(
                "[COMPROBADO POR EL PROGRAMA]: {} no aparece en ningún archivo de este proyecto. Si la petición lo da por existente, está equivocada: responde diciéndolo y no lo documentes ni lo programes. Si te piden crearlo desde cero, o es un nombre ajeno al proyecto, ignora esta nota.",
                quoted(&st.absent)
            )
        })
    }

    /// Frena una vez el escrito que trata de algo inexistente. Si el modelo insiste se respeta, pero el
    /// usuario lo sabrá.
    pub fn check_unfounded(&self, tool: &str, raw_args: &str) -> Option<String> {
        if !crate::tools::is_edit_tool(tool) {
            return None;
        }
        let args: Value = serde_json::from_str(raw_args).unwrap_or(Value::Null);
        let path = args["path"].as_str().unwrap_or("").replace('\\', "/");
        let text = format!("{} {} {}", path, args["content"].as_str().unwrap_or(""), args["replace"].as_str().unwrap_or("")).to_lowercase();
        let mut st = self.state.lock().unwrap();
        let about: Vec<String> = st.absent.iter().filter(|t| text.contains(&t.to_lowercase())).cloned().collect();
        if about.is_empty() {
            return None;
        }
        if st.premise_blocks > 0 {
            if !st.unfounded.contains(&path) {
                st.unfounded.push(path);
            }
            return None;
        }
        st.premise_blocks += 1;
        Some(format!(
            "[ERROR PREMISA FALSA]: ibas a escribir sobre {}, que no aparece en ningún archivo del proyecto; no se escribió nada. Si la petición lo daba por existente, termina ya: responde al usuario que no existe y qué hay en su lugar. Solo si te pidieron crearlo desde cero, repite la escritura.",
            quoted(&about)
        ))
    }

    /// Aviso final para el usuario, lo cuente o no el modelo.
    pub fn unfounded_warning(&self) -> Option<String> {
        let st = self.state.lock().unwrap();
        (!st.unfounded.is_empty()).then(|| {
            format!("{} no existía en el proyecto antes de esta petición: lo escrito en {} puede ser inventado", quoted(&st.absent), st.unfounded.join(", "))
        })
    }

    /// Reserva el último 15 % para la síntesis y el informe final.
    pub fn with_minutes(mut self, minutes: u64) -> Self {
        self.closes_at = (minutes > 0).then(|| Instant::now() + Duration::from_secs(minutes * 51));
        self.ends_at = (minutes > 0).then(|| Instant::now() + Duration::from_secs(minutes * 60));
        self
    }

    #[cfg(test)]
    pub fn already_closing(mut self) -> Self {
        self.closes_at = Some(Instant::now());
        self
    }

    pub fn time_is_up(&self) -> bool {
        self.closes_at.is_some_and(|t| Instant::now() >= t)
    }

    /// Lo que se puede esperar aún a una respuesta del modelo. Deja siempre un mínimo para el informe
    /// final, pero un servidor colgado no puede alargar la petición sin límite.
    pub fn patience(&self) -> Option<Duration> {
        self.ends_at.map(|t| t.saturating_duration_since(Instant::now()).max(Duration::from_secs(60)))
    }

    /// Quita los que otro agente ya abrió: el encargo cita `manual.md` y es `docs/manual.md`.
    pub fn without_known(mut self, seen: &[PathBuf]) -> Self {
        let name = |p: &str| p.replace('\\', "/").rsplit('/').next().unwrap_or_default().to_lowercase();
        self.missing.retain(|(cited, _)| !seen.iter().any(|f| name(&f.to_string_lossy()) == name(cited)));
        self
    }

    /// Aviso para el agente principal: archivos que la petición da por existentes y no están. Sin esto,
    /// un modelo pequeño lee otro parecido y responde como si fuera el pedido.
    pub fn missing_note(&self) -> Option<String> {
        (!self.missing.is_empty()).then(|| {
            let list: Vec<String> = self
                .missing
                .iter()
                .map(|(c, near)| if near.is_empty() { format!("`{}`", c) } else { format!("`{}` (en su lugar hay: {})", c, near.join(", ")) })
                .collect();
            format!(
                "[Nota del harness: ahora mismo no existe {}. Si es un archivo que debías leer, dilo claramente en tu respuesta aunque uses otro; si es uno que vas a crear, ignora esta nota.]",
                list.join("; ")
            )
        })
    }

    /// Lo que pidió el usuario, acotado para no llenar el contexto de un modelo pequeño.
    pub fn request_excerpt(&self) -> String {
        let one_line = self.request.split_whitespace().collect::<Vec<_>>().join(" ");
        if one_line.chars().count() <= 700 {
            return one_line;
        }
        format!("{}…", one_line.chars().take(700).collect::<String>())
    }

    /// Recordatorio para un subagente: el resumen del manager puede perder requisitos por el camino.
    /// Solo la recibe quien edita: un modelo pequeño que debía revisar la tomaba como encargo propio
    /// y rehacía el trabajo de otro.
    pub fn request_note(&self, brief: &str, edits: bool) -> Option<String> {
        (self.request != brief.trim() && !self.request.is_empty()).then(|| {
            if !edits {
                return "[TU PAPEL]: lee, prueba o revisa. No crees ni reescribas archivos del proyecto salvo que tu encargo lo pida; si algo está mal, descríbelo en tu reporte.".to_string();
            }
            format!(
                "[PETICIÓN ORIGINAL DEL USUARIO, solo como contexto: haz únicamente tu encargo de arriba, sin contradecir sus requisitos ni sus carpetas. Lo que ya exista lo hizo otro agente: mejóralo, no lo rehagas]: «{}»",
                self.request_excerpt()
            )
        })
    }

    /// Aviso para el primer turno de un agente que escribe: evita que genere un archivo entero
    /// solo para ver cómo se le rechaza (caro con modelos lentos).
    pub fn reminder(&self) -> Option<String> {
        let st = self.state.lock().unwrap();
        let pending: Vec<&Source> = st.sources.iter().filter(|s| !s.read).collect();
        (!pending.is_empty()).then(|| {
            format!(
                "[FUENTE OBLIGATORIA]: lee {} antes de escribir sobre ello y usa solo datos que aparezcan ahí.",
                describe(&pending)
            )
        })
    }

    /// Bytes de los archivos que la petición manda leer.
    pub fn cited_bytes(&self, workspace: &Path) -> u64 {
        let st = self.state.lock().unwrap();
        st.sources.iter().filter_map(|s| crate::tools::text_bytes(&workspace.join(&s.path))).sum()
    }

    /// Fuentes citadas con un nombre que no existe tal cual en el workspace.
    pub fn renamed_note(&self) -> Option<String> {
        let st = self.state.lock().unwrap();
        let renamed: Vec<&Source> = st.sources.iter().filter(|s| is_renamed(s)).collect();
        (!renamed.is_empty()).then(|| format!("[Nota del harness: la fuente citada es {}]", describe(&renamed)))
    }

    /// Registra como leída cualquier fuente que la herramienta haya abierto con éxito.
    pub fn note_tool(&self, tool: &str, raw_args: &str) {
        if !matches!(tool, "read_file" | "shell_exec" | "vision_inspect") {
            return;
        }
        let args: Value = serde_json::from_str(raw_args).unwrap_or(Value::Null);
        let mut st = self.state.lock().unwrap();
        for s in st.sources.iter_mut().filter(|s| !s.read) {
            let path = s.path.to_lowercase();
            s.read = match tool {
                "shell_exec" => args["command"].as_str().is_some_and(|c| norm(c).contains(&path)),
                "vision_inspect" => args["target"].as_str().is_some_and(|t| same_path(t, &path)),
                _ => args["path"].as_str().is_some_and(|t| same_path(t, &path)),
            };
        }
    }

    /// `Some(error)` si la escritura debe esperar a que se lea una fuente citada.
    /// Con `warn_only` (modelos que trabajan por su cuenta) no frena: solo queda el aviso del reporte.
    pub fn check_write(&self, tool: &str, raw_args: &str, allowed: &[String], warn_only: bool) -> Option<String> {
        // Un agente que no puede leer no podría cumplirla
        if !crate::tools::is_edit_tool(tool) || !allowed.iter().any(|t| t == "read_file") {
            return None;
        }
        let args: Value = serde_json::from_str(raw_args).unwrap_or(Value::Null);
        let target = args["path"].as_str().unwrap_or("");
        let mut st = self.state.lock().unwrap();
        // El propio archivo que se edita o se crea es el objetivo, no la fuente
        let pending: Vec<&Source> = st
            .sources
            .iter()
            .filter(|s| !s.read && !same_path(target, &s.path.to_lowercase()) && !same_path(target, &norm(&s.cited)))
            .collect();
        if pending.is_empty() {
            return None;
        }
        let what = describe(&pending);
        if warn_only || st.blocks >= MAX_BLOCKS {
            st.written_unread = true;
            return None;
        }
        st.blocks += 1;
        Some(format!(
            "[ERROR FUENTE SIN LEER]: el encargo se basa en {} y ningún agente lo ha leído todavía; no se escribió nada. Ábrelo con `read_file` y vuelve a escribir usando solo datos que aparezcan ahí. No inventes comandos, cifras ni enlaces.",
            what
        ))
    }

    /// Páginas HTML escritas durante la petición, por cualquier agente.
    pub fn note_page(&self, file: &Path) {
        let html = file.extension().is_some_and(|e| e.eq_ignore_ascii_case("html") || e.eq_ignore_ascii_case("htm"));
        let mut st = self.state.lock().unwrap();
        if html && !st.pages.iter().any(|p| p == file) {
            st.pages.push(file.to_path_buf());
        }
    }

    /// Anota un archivo cuyo contenido ya vio algún agente; el último visto queda al final.
    pub fn note_seen(&self, file: &Path) {
        let mut st = self.state.lock().unwrap();
        st.seen.retain(|p| p != file);
        st.seen.push(file.to_path_buf());
    }

    /// Lo visto en la petición, primero lo más reciente.
    pub fn seen(&self) -> Vec<PathBuf> {
        self.state.lock().unwrap().seen.iter().rev().cloned().collect()
    }

    pub fn pages(&self) -> Vec<PathBuf> {
        self.state.lock().unwrap().pages.iter().filter(|p| p.is_file()).cloned().collect()
    }

    /// Advertencia para el reporte si se acabó escribiendo sin leer la fuente.
    pub fn unread_warning(&self) -> Option<String> {
        let st = self.state.lock().unwrap();
        let pending: Vec<&Source> = st.sources.iter().filter(|s| !s.read).collect();
        (st.written_unread && !pending.is_empty()).then(|| {
            format!(
                "[AVISO DEL HARNESS]: se escribió sin leer {}. No des sus datos por verificados.",
                describe(&pending)
            )
        })
    }
}

fn quoted(terms: &[String]) -> String {
    terms.iter().map(|t| format!("«{}»", t)).collect::<Vec<_>>().join(", ")
}

fn is_renamed(s: &Source) -> bool {
    norm(&s.cited) != s.path.to_lowercase()
}

fn describe(sources: &[&Source]) -> String {
    sources
        .iter()
        .map(|s| {
            if is_renamed(s) {
                format!("`{}` (citado como `{}`)", s.path, s.cited)
            } else {
                format!("`{}`", s.path)
            }
        })
        .collect::<Vec<_>>()
        .join(", ")
}

/// `raw` (relativa o absoluta) apunta a `rel` (relativa al workspace, en minúsculas).
fn same_path(raw: &str, rel: &str) -> bool {
    let raw = norm(raw);
    raw == rel || (Path::new(&raw).is_absolute() && raw.ends_with(&format!("/{}", rel)))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn ws(tag: &str, files: &[&str]) -> PathBuf {
        let d = std::env::temp_dir().join(format!("oai_gate_{}_{}", tag, std::process::id()));
        std::fs::create_dir_all(&d).unwrap();
        for f in files {
            std::fs::write(d.join(f), "x").unwrap();
        }
        d
    }
    fn tools() -> Vec<String> {
        vec!["read_file".into(), "write_file".into()]
    }
    fn write(g: &SourceGate, path: &str) -> Option<String> {
        g.check_write("write_file", &json!({ "path": path, "content": "x" }).to_string(), &tools(), false)
    }

    #[test]
    fn blocks_until_the_renamed_source_is_read() {
        let d = ws("ren", &["README.es.md", "otro.md"]);
        let g = SourceGate::from_request(&d, "requiero que leas su README.md y hagas una página en web/");
        assert!(g.renamed_note().unwrap().contains("README.es.md"));
        assert!(write(&g, "web/index.html").unwrap().contains("README.es.md"));
        g.note_tool("read_file", &json!({ "path": "otro.md" }).to_string());
        assert!(write(&g, "web/index.html").is_some());
        let abs = d.join("README.es.md").to_string_lossy().to_string();
        g.note_tool("read_file", &json!({ "path": abs }).to_string());
        assert!(write(&g, "web/index.html").is_none());
        assert!(g.reminder().is_none() && g.unread_warning().is_none());
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn does_not_interfere_with_ordinary_edits() {
        let d = ws("ord", &["a.rs", "SPEC.md"]);
        // Sin intención de lectura, sin archivo existente, o el citado es el propio objetivo
        for (goal, target) in [
            ("arregla el bug de a.rs", "b.rs"),
            ("lee https://example.com/SPEC.md y crea x.md", "x.md"),
            ("usa Node.js 20.1 según convenga", "x.js"),
            ("lee a.rs y corrígelo", "a.rs"),
        ] {
            assert!(write(&SourceGate::from_request(&d, goal), target).is_none(), "{}", goal);
        }
        let g = SourceGate::from_request(&d, "corrige a.rs según SPEC.md");
        g.note_tool("shell_exec", r#"{"command":"cat SPEC.md"}"#);
        assert!(write(&g, "a.rs").is_none());
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn yields_after_repeated_blocks_and_warns() {
        let d = ws("yield", &["SPEC.md"]);
        let g = SourceGate::from_request(&d, "read SPEC.md and write the page");
        assert!(write(&g, "p.html").is_some() && write(&g, "p.html").is_some());
        assert!(g.unread_warning().is_none());
        assert!(write(&g, "p.html").is_none());
        assert!(g.unread_warning().unwrap().contains("SPEC.md"));
        // Quien no tiene read_file no queda bloqueado
        let g = SourceGate::from_request(&d, "read SPEC.md and write the page");
        assert!(g.check_write("write_file", r#"{"path":"p"}"#, &["write_file".into()], false).is_none());
        let _ = std::fs::remove_dir_all(&d);
    }

    #[tokio::test]
    async fn what_the_request_takes_for_granted_is_checked_by_the_program() {
        let d = ws("premisa", &["cli.js"]);
        std::fs::write(d.join("cli.js"), "export const exportar = 1; // usa Postgres").unwrap();
        for (text, absent) in [
            ("En la versión 2.4 añadimos la exportación a Excel. Documenta cómo se usa.", true),
            ("Explica cómo funciona `cifrarNota` en docs/cifrado.md", true),
            ("Documenta la opción --simular de la consola", true),
            ("¿Para qué sirve el parámetro `prioridad` y qué valores admite?", true),
            ("¿Qué hace `exportar`?", false),
            // Existe
            ("Explica cómo se usa exportar con Postgres", false),
            ("Documenta en Markdown y en Español la consola", false),
            // Crear algo nuevo no es una premisa falsa
            ("Crea una tabla para exportar a Excel", false),
        ] {
            let g = SourceGate::from_request(&d, text);
            g.check_premise(&d).await;
            assert_eq!(g.absent_note().is_some(), absent, "{}: {:?}", text, g.absent_note());
        }
        let g = SourceGate::from_request(&d, "Añadimos la exportación a Excel. Documenta cómo se usa");
        g.check_premise(&d).await;
        let doc = json!({ "path": "docs/excel.md", "content": "Usa exportar --excel" }).to_string();
        assert!(g.check_unfounded("write_file", &json!({ "path": "a.md", "content": "hola" }).to_string()).is_none());
        assert!(g.check_unfounded("write_file", &doc).unwrap().contains("«Excel»") && g.unfounded_warning().is_none());
        // Insistir se respeta, pero queda dicho
        assert!(g.check_unfounded("write_file", &doc).is_none());
        assert!(g.unfounded_warning().unwrap().contains("docs/excel.md"));
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn cited_files_that_do_not_exist_are_announced() {
        let ws = std::env::temp_dir().join(format!("oai_missing_{}", std::process::id()));
        std::fs::create_dir_all(ws.join("docs")).unwrap();
        std::fs::write(ws.join("docs/manual.md"), "x").unwrap();
        let note = |t: &str| SourceGate::from_request(&ws, t).missing_note();
        let n = note("Lee docs/GUIA.md y dime qué explica").unwrap();
        assert!(n.contains("`docs/GUIA.md`") && n.contains("docs/manual.md"), "{}", n);
        assert!(note("Lee docs/manual.md y resume").is_none());
        let brief = || SourceGate::from_request(&ws, "revisa lo que dice manual.md");
        assert!(brief().missing_note().is_some());
        assert!(brief().without_known(&[ws.join("docs/manual.md")]).missing_note().is_none());
        assert!(note("Según la web de Node.js, revisa el puerto").is_none(), "una tecnología no es un archivo");
        assert!(note("Lee ../../otro/secreto.md").is_none_or(|n| !n.contains("..//")));
        let _ = std::fs::remove_dir_all(&ws);
    }

    #[test]
    fn a_hung_server_cannot_outlast_the_time_limit() {
        let g = SourceGate::from_request(Path::new("."), "x");
        assert!(g.patience().is_none(), "sin límite no hay corte");
        let left = g.with_minutes(5).patience().unwrap();
        assert!(left <= Duration::from_secs(300) && left > Duration::from_secs(290));
    }
}
