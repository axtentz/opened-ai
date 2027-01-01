//! El encargo que recibe un subagente y su registro en disco. El TI Manager solo decide qué hacer: el
//! programa valida el encargo, añade lo que ya se leyó y guarda la conversación para poder retomarla.
//! Así el subagente no ocupa el contexto del manager, pero tampoco se pierde lo que aprendió.

use crate::config::HarnessConfig;
use crate::core::client::ChatMessage;
use crate::tools::{fsutil, is_edit_tool};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::fs;
use std::path::{Path, PathBuf};
use std::time::SystemTime;

const DIR: &str = ".harness/subagents";
/// Conversaciones que se conservan por proyecto.
const KEEP: usize = 20;
/// Línea con la que un subagente pide el dato que le falta.
pub const QUESTION: &str = "PREGUNTA:";

/// Lo que decide el TI Manager.
#[derive(Debug, Clone, Default)]
pub struct Assignment {
    pub agent: String,
    pub brief: String,
    pub hints: Option<String>,
    /// Archivos que debe crear o cambiar.
    pub files: Vec<String>,
    /// Subagente anterior que se retoma con su conversación.
    pub resume: Option<String>,
}

/// Ruta corta para el modelo, venga o no `file` en su forma canónica (`\\\\?\\C:\\…` en Windows).
pub fn relative(workspace: &Path, file: &Path) -> String {
    let root = workspace.canonicalize().unwrap_or_else(|_| workspace.to_path_buf());
    let full = file.canonicalize().unwrap_or_else(|_| file.to_path_buf());
    full.strip_prefix(&root).or_else(|_| file.strip_prefix(workspace)).unwrap_or(file).to_string_lossy().replace('\\', "/")
}

impl Assignment {
    pub fn from_args(args: &Value) -> Self {
        let text = |keys: &[&str]| keys.iter().find_map(|k| args[*k].as_str()).map(|s| s.trim().to_string()).filter(|s| !s.is_empty());
        // Los modelos pequeños mandan a menudo un texto donde se pide una lista
        let files = match &args["files"] {
            Value::Array(a) => a.iter().filter_map(|v| v.as_str()).map(String::from).collect(),
            Value::String(s) => serde_json::from_str::<Vec<String>>(s).unwrap_or_else(|_| s.split([',', '\n']).map(String::from).collect()),
            _ => Vec::new(),
        };
        Self {
            agent: text(&["agent_name", "subagent"]).unwrap_or_default(),
            brief: text(&["task_brief", "task", "prompt", "instructions", "description"]).unwrap_or_default(),
            hints: text(&["context_hints"]),
            files: files.into_iter().map(|f| f.trim().to_string()).filter(|f| !f.is_empty()).collect(),
            resume: text(&["resume"]).filter(|r| !matches!(r.as_str(), "null" | "none" | "None" | "-")),
        }
    }

    /// Comprueba con hechos que el encargo se puede cumplir, antes de gastar un turno del modelo.
    pub fn check(&mut self, config: &HarnessConfig, workspace: &Path) -> Result<(), String> {
        // Un modelo pequeño nombra al subagente anterior en el texto en vez de usar `resume`
        if self.resume.is_none() {
            let words: Vec<&str> = self.brief.split(|c: char| !(c.is_ascii_alphanumeric() || matches!(c, '_' | '-'))).collect();
            self.resume = Record::ids(workspace).into_iter().rev().find(|id| words.contains(&id.as_str()));
        }
        if let Some(id) = &self.resume {
            let Some(r) = Record::load(workspace, id) else {
                let known = Record::ids(workspace);
                let list = if known.is_empty() { "no hay ninguno".to_string() } else { known.join(", ") };
                return Err(format!("[ERROR delegate_subagent]: no existe el subagente `{}` para retomar ({}). Quita `resume` para empezar uno nuevo.", id, list));
            };
            self.agent = r.agent;
        }
        if self.agent.is_empty() || self.brief.is_empty() {
            return Err("[ERROR delegate_subagent]: falta `agent_name` o `task_brief` no vacío. Indica en <150 palabras el archivo objetivo y los cambios exactos.".into());
        }
        let mut names: Vec<&str> = config.agents.keys().map(String::as_str).filter(|n| *n != "ti_manager").collect();
        names.sort();
        let Some(a) = config.agents.get(&self.agent).filter(|_| self.agent != "ti_manager") else {
            return Err(format!("[ERROR delegate_subagent]: no existe el subagente `{}`. Disponibles: {}.", self.agent, names.join(", ")));
        };
        if !self.files.is_empty() && !a.allowed_tools.iter().any(|t| is_edit_tool(t)) {
            names.retain(|n| config.agents[*n].allowed_tools.iter().any(|t| is_edit_tool(t)));
            return Err(format!(
                "[ERROR delegate_subagent]: `{}` no puede crear ni cambiar archivos y el encargo pide {}. Pueden hacerlo: {}. Si solo debe leer o probar, deja `files` vacío.",
                self.agent,
                self.files.join(", "),
                names.join(", ")
            ));
        }
        Ok(())
    }

    /// Archivos encargados que no están en disco.
    pub fn undelivered(&self, workspace: &Path) -> Vec<String> {
        self.files.iter().filter(|f| !f.contains(['*', '?']) && !workspace.join(f).exists()).cloned().collect()
    }

    /// Contenido de los archivos ya leídos que el encargo menciona, hasta `max_chars`; del resto, solo la
    /// ruta. Evita que cada subagente empiece releyendo lo mismo. Devuelve también los incluidos.
    pub fn known_files_block(&self, workspace: &Path, seen: &[PathBuf], max_chars: usize) -> (String, Vec<PathBuf>) {
        let wanted = format!("{} {} {}", self.brief, self.hints.as_deref().unwrap_or(""), self.files.join(" ")).to_lowercase();
        let (mut body, mut included, mut others, mut room) = (String::new(), Vec::new(), Vec::new(), max_chars);
        for file in seen.iter().filter(|f| f.is_file()) {
            let rel = relative(workspace, file);
            let name = file.file_name().map(|n| n.to_string_lossy().to_lowercase()).unwrap_or_default();
            let text = wanted.contains(&name).then(|| crate::tools::text_of(file).ok()).flatten().map(|(t, _)| t);
            match text.filter(|t| !t.is_empty() && t.len() <= room) {
                Some(t) => {
                    room -= t.len();
                    body.push_str(&format!("--- {}{}\n{}\n", rel, GIVEN_WHOLE, t.trim_end()));
                    included.push(file.clone());
                }
                None => others.push(rel),
            }
        }
        let mut out = String::new();
        if !body.is_empty() {
            out.push_str(&format!("\n\n[ARCHIVOS YA LEÍDOS; así están ahora, no hace falta que los vuelvas a abrir]:\n{}", body));
        }
        if !others.is_empty() {
            others.truncate(12);
            out.push_str(&format!("\n\n[OTROS ARCHIVOS VISTOS EN ESTA PETICIÓN]: {}", others.join(", ")));
        }
        (out, included)
    }
}

/// Final de la línea que encabeza un archivo entregado entero con el encargo.
pub(crate) const GIVEN_WHOLE: &str = " (completo) ---";

/// Conversación de un subagente, guardada al terminar.
#[derive(Serialize, Deserialize)]
pub struct Record {
    pub agent: String,
    pub status: String,
    pub messages: Vec<ChatMessage>,
    /// Archivos cuyo contenido conocía.
    pub known: Vec<PathBuf>,
}

impl Record {
    fn path(workspace: &Path, id: &str) -> Option<PathBuf> {
        let safe = !id.is_empty() && id.len() <= 64 && id.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '-'));
        safe.then(|| workspace.join(DIR).join(format!("{}.json", id)))
    }

    /// Del más antiguo al más reciente.
    fn ids(workspace: &Path) -> Vec<String> {
        let mut v: Vec<(SystemTime, String)> = fs::read_dir(workspace.join(DIR))
            .into_iter()
            .flatten()
            .flatten()
            .filter_map(|e| {
                let id = e.file_name().to_string_lossy().strip_suffix(".json")?.to_string();
                Some((e.metadata().ok()?.modified().ok()?, id))
            })
            .collect();
        v.sort();
        v.into_iter().map(|(_, id)| id).collect()
    }

    pub fn load(workspace: &Path, id: &str) -> Option<Self> {
        let r: Self = serde_json::from_str(&fs::read_to_string(Self::path(workspace, id)?).ok()?).ok()?;
        (r.messages.len() >= 2).then_some(r)
    }

    /// Archivos que conocía y que otro cambió después de que terminara.
    pub fn changed_since(&self, workspace: &Path, id: &str) -> Vec<PathBuf> {
        let modified = |p: &Path| fs::metadata(p).and_then(|m| m.modified()).ok();
        let Some(saved) = Self::path(workspace, id).and_then(|p| modified(&p)) else { return self.known.clone() };
        self.known.iter().filter(|f| modified(f).is_none_or(|t| t > saved)).cloned().collect()
    }

    /// Siguiente nombre libre: `semi_sr_dev-3`. Corto, para que un modelo pequeño lo copie bien.
    pub fn next_id(workspace: &Path, agent: &str) -> String {
        let prefix = format!("{}-", agent);
        let last = Self::ids(workspace).iter().filter_map(|id| id.strip_prefix(&prefix)?.parse::<usize>().ok()).max().unwrap_or(0);
        format!("{}{}", prefix, last + 1)
    }

    pub fn save(&self, workspace: &Path, id: &str) -> bool {
        let Some(path) = Self::path(workspace, id) else { return false };
        let Ok(body) = serde_json::to_vec(self) else { return false };
        let ok = fsutil::atomic_write(&path, &body).is_ok();
        let ids = Self::ids(workspace);
        for old in &ids[..ids.len().saturating_sub(KEEP)] {
            for ext in ["json", "md"] {
                let _ = fs::remove_file(workspace.join(DIR).join(format!("{}.{}", old, ext)));
            }
        }
        ok
    }

    /// Guarda el informe entero cuando al manager le llega recortado. Devuelve la ruta relativa.
    pub fn save_report(workspace: &Path, id: &str, text: &str) -> Option<String> {
        let rel = format!("{}/{}.md", DIR, id);
        Self::path(workspace, id)?;
        fsutil::atomic_write(&workspace.join(&rel), text.as_bytes()).ok().map(|_| rel)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn ws(tag: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("oai_assign_{}_{}", tag, std::process::id()));
        let _ = fs::remove_dir_all(&d);
        fs::create_dir_all(&d).unwrap();
        d
    }

    fn cfg() -> HarnessConfig {
        serde_yaml::from_str(
            "agents:\n  ti_manager:\n    model: m\n  explorer:\n    model: m\n    allowed_tools: [read_file]\n  dev:\n    model: m\n    allowed_tools: [read_file, apply_diff]\n",
        )
        .unwrap()
    }

    #[test]
    fn impossible_assignments_are_rejected_with_the_way_out() {
        let d = ws("check");
        let check = |v: Value| Assignment::from_args(&v).check(&cfg(), &d);
        assert!(check(json!({ "agent_name": "dev", "task_brief": "haz x", "files": ["a.rs"] })).is_ok());
        assert!(check(json!({ "agent_name": "explorer", "task_brief": "mira x", "files": [] })).is_ok());
        let e = check(json!({ "agent_name": "explorer", "task_brief": "edita", "files": "a.rs, b.rs" })).unwrap_err();
        assert!(e.contains("a.rs, b.rs") && e.contains("Pueden hacerlo: dev."), "{}", e);
        assert!(check(json!({ "agent_name": "nadie", "task_brief": "x" })).unwrap_err().contains("dev, explorer"));
        assert!(check(json!({ "agent_name": "ti_manager", "task_brief": "x" })).is_err());
        assert!(check(json!({ "task_brief": "sigue", "resume": "../../secreto" })).unwrap_err().contains("no existe"));
        let _ = fs::remove_dir_all(&d);
    }

    #[test]
    fn only_mentioned_files_travel_and_only_if_they_fit() {
        let d = ws("block");
        for (n, t) in [("a.py", "def a(): pass"), ("b.py", "def b(): pass"), ("largo.py", &"x = 1\n".repeat(500) as &str)] {
            fs::write(d.join(n), t).unwrap();
        }
        // En forma canónica, como los guarda el programa
        let seen: Vec<PathBuf> = ["a.py", "b.py", "largo.py"].iter().map(|n| d.join(n).canonicalize().unwrap()).collect();
        let a = Assignment { brief: "une a.py y largo.py en main.py".into(), ..Default::default() };
        let (text, included) = a.known_files_block(&d, &seen, 1000);
        assert!(text.contains("def a()") && !text.contains("def b()") && !text.contains("x = 1"), "{}", text);
        assert!(text.contains("--- a.py (completo)") && text.contains("PETICIÓN]: b.py, largo.py"), "{}", text);
        assert_eq!(included, seen[..1]);
        let _ = fs::remove_dir_all(&d);
    }

    #[test]
    fn records_are_numbered_and_the_oldest_are_dropped() {
        let d = ws("rec");
        let rec = || Record { agent: "dev".into(), status: "COMPLETED".into(), messages: vec![ChatMessage::system("s"), ChatMessage::user("u")], known: vec![] };
        for i in 1..=KEEP + 3 {
            let id = Record::next_id(&d, "dev");
            assert_eq!(id, format!("dev-{}", i));
            assert!(rec().save(&d, &id));
            // Evita empates en la fecha de modificación
            std::thread::sleep(std::time::Duration::from_millis(15));
        }
        assert_eq!(Record::ids(&d).len(), KEEP);
        // Nombrarlo en el texto equivale a usar `resume`; uno que no existe es solo texto
        for (brief, want) in [("Sigue con \"dev-20\" y corrige", Some("dev-20")), ("Corrige lo de dev-2", None), ("dev-201", None)] {
            let mut a = Assignment { agent: "dev".into(), brief: brief.into(), ..Default::default() };
            a.check(&cfg(), &d).unwrap();
            assert_eq!(a.resume.as_deref(), want, "{}", brief);
        }
        assert!(Record::load(&d, "dev-1").is_none() && Record::load(&d, "dev-23").is_some());
        assert!(!rec().save(&d, "../fuera"));
        let _ = fs::remove_dir_all(&d);
    }
}
