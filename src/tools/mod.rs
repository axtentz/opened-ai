pub mod args;
pub mod bg_process;
pub mod cdp;
pub mod diagnostics;
pub mod copy_code;
pub mod fsutil;
pub mod mcp_client;
pub mod page_check;
pub mod proc;
pub mod static_server;
pub mod vision_cdp;
pub mod documents;
mod web_fetch;
pub mod web_pages;
pub mod web_rag;
pub mod web_search;

use crate::config::HarnessConfig;
use crate::core::checkpoint;
use crate::core::sandbox::{self, Access, ApprovalRequest};
use crate::interfaces::tui_hud;
use crate::skills::{format_skills_catalog, load_skill_body};
use fsutil::{DiffError, DiffMatch};
use regex::{Regex, RegexBuilder};
use serde_json::{json, Value};
use std::fs;
use std::path::{Path, PathBuf};
use std::time::Duration;

/// Catálogo completo de herramientas reconocidas (la config se valida contra esta lista).
pub const ALL_TOOLS: &[&str] = &[
    "delegate_subagent",
    "update_plan",
    "list_files",
    "read_file",
    "write_file",
    "append_file",
    "copy_code",
    "apply_diff",
    "search_code",
    "find_files",
    "project_memory",
    "clarify",
    "shell_exec",
    "git_checkpoint",
    "git_rollback",
    "git_diff",
    "bg_start",
    "bg_logs",
    "bg_kill",
    "serve_folder",
    "list_skills",
    "load_skill",
    "web_rag",
    "vision_inspect",
];

pub fn is_edit_tool(name: &str) -> bool {
    matches!(name, "write_file" | "append_file" | "apply_diff" | "copy_code")
}

/// Quien puede crear archivos puede también continuarlos: sin `append_file`, un archivo largo que no
/// cabe en una respuesta obliga a reescribirlo entero cada vez. Y sin `copy_code`, a volver a generar
/// código que ya está en el disco.
pub fn with_companions(mut allowed: Vec<String>) -> Vec<String> {
    if let Some(i) = allowed.iter().position(|t| t == "write_file") {
        if !allowed.iter().any(|t| t == "append_file") {
            allowed.insert(i + 1, "append_file".into());
        }
        if !allowed.iter().any(|t| t == "copy_code") {
            allowed.insert(i + 1, "copy_code".into());
        }
    }
    allowed
}

/// Contexto de ejecución de una herramienta para un agente concreto.
pub struct ToolCtx<'a> {
    pub workspace: &'a Path,
    pub config: &'a HarnessConfig,
    pub agent: &'a str,
    pub allowed: &'a [String],
}

impl ToolCtx<'_> {
    fn extra_read(&self) -> Vec<PathBuf> {
        self.config.extra_read_dirs()
    }
    fn resolve(&self, raw: &str, access: Access) -> Result<PathBuf, String> {
        sandbox::resolve(self.workspace, raw, access, &self.extra_read())
    }
    fn context_tokens(&self) -> usize {
        let global = self.config.context_budget.max_context_tokens;
        self.config.agents.get(self.agent).map_or(global, |a| a.context_limit(global))
    }
    fn rel(&self, p: &Path) -> String {
        sandbox::display_rel(self.workspace, p)
    }
    fn approval(&self, tool: &str, subject: impl Into<String>) -> ApprovalRequest {
        ApprovalRequest {
            tool: tool.to_string(),
            subject: subject.into(),
            reason: String::new(),
            agent: self.agent.to_string(),
        }
    }
}

pub struct ToolOutput {
    pub text: String,
    pub ok: bool,
    /// La herramienta cambió (o pudo cambiar) el estado del workspace.
    pub mutated: bool,
}

impl ToolOutput {
    fn ok(text: impl Into<String>) -> Self {
        Self { text: text.into(), ok: true, mutated: false }
    }
    fn err(text: impl Into<String>) -> Self {
        Self { text: text.into(), ok: false, mutated: false }
    }
    fn mutated(mut self) -> Self {
        self.mutated = self.ok;
        self
    }
    fn from_text(text: String) -> Self {
        let ok = !(text.starts_with("[ERROR") || text.starts_with("[PERMISO") || text.starts_with("⚠️ [bg_start]"));
        Self { text, ok, mutated: false }
    }
}

/// Devuelve los esquemas JSON planos y compactos (para evitar bloqueos GBNF en ik_llama.cpp)
/// filtrados únicamente por las herramientas permitidas para el agente actual.
pub fn get_tools_schema(allowed_tools: &[String]) -> Vec<Value> {
    let mut schemas = Vec::new();

    for tool in allowed_tools {
        let schema = match tool.as_str() {
            "delegate_subagent" => json!({
                "type": "function",
                "function": {
                    "name": "delegate_subagent",
                    "description": "Encarga una pieza de trabajo a un subagente. El programa le pasa la petición original y los archivos ya leídos que menciones; con `resume` sigue uno anterior sin perder lo que aprendió.",
                    "parameters": {
                        "type": "object",
                        "properties": {
                            "agent_name": {
                                "type": "string",
                                "description": "Nombre del subagente en config.yaml (ej. explorer, software_architect, semi_sr_dev, qa_tester, web_researcher, frontend_inspector, security_auditor)"
                            },
                            "task_brief": {
                                "type": "string",
                                "description": "Instrucción clara y autocontenida de lo que debe hacer y entregar"
                            },
                            "context_hints": {
                                "type": "string",
                                "description": "Rutas de archivos o contexto relevante opcional"
                            },
                            "files": {
                                "type": "array",
                                "items": { "type": "string" },
                                "description": "Archivos que debe crear o cambiar; vacío si solo lee o prueba"
                            },
                            "resume": {
                                "type": "string",
                                "description": "Id de un subagente anterior para corregir, continuar o responder su pregunta"
                            }
                        },
                        "required": ["agent_name", "task_brief"]
                    }
                }
            }),
            "update_plan" => json!({
                "type": "function",
                "function": {
                    "name": "update_plan",
                    "description": "Actualiza el archivo .harness/PLAN.md con el progreso de tareas.",
                    "parameters": {
                        "type": "object",
                        "properties": {
                            "plan_markdown": {
                                "type": "string",
                                "description": "Contenido Markdown actualizado del plan"
                            }
                        },
                        "required": ["plan_markdown"]
                    }
                }
            }),
            "list_files" => json!({
                "type": "function",
                "function": {
                    "name": "list_files",
                    "description": "Lista archivos del directorio de trabajo ignorando .git, target y node_modules.",
                    "parameters": {
                        "type": "object",
                        "properties": {
                            "subdir": {
                                "type": "string",
                                "description": "Subdirectorio relativo opcional (por defecto '.')"
                            }
                        }
                    }
                }
            }),
            "read_file" => json!({
                "type": "function",
                "function": {
                    "name": "read_file",
                    "description": "Lee un archivo con números de línea, por tramos. También Word, Excel, PowerPoint, PDF y Jupyter.",
                    "parameters": {
                        "type": "object",
                        "properties": {
                            "path": { "type": "string", "description": "Ruta relativa o absoluta del archivo" },
                            "start_line": { "type": "integer", "description": "Línea inicial (1-based, default 1)" },
                            "end_line": { "type": "integer", "description": "Línea final (default 200)" }
                        },
                        "required": ["path"]
                    }
                }
            }),
            "write_file" => json!({
                "type": "function",
                "function": {
                    "name": "write_file",
                    "description": "Crea o sobrescribe un archivo completo. Si es largo, escribe la primera parte y sigue con `append_file`.",
                    "parameters": {
                        "type": "object",
                        "properties": {
                            "path": { "type": "string", "description": "Ruta del archivo" },
                            "content": { "type": "string", "description": "Contenido completo a escribir" }
                        },
                        "required": ["path", "content"]
                    }
                }
            }),
            "copy_code" => json!({
                "type": "function",
                "function": {
                    "name": "copy_code",
                    "description": "Copia código que ya existe en otros archivos a `path`, exacto y sin que tengas que reescribirlo ni leerlo entero. Úsala para unir, separar o reutilizar archivos. Si `path` existe, añade al final. Ajusta importaciones y avisa de nombres repetidos. No cambia los originales.",
                    "parameters": {
                        "type": "object",
                        "properties": {
                            "path": { "type": "string", "description": "Archivo de destino" },
                            "from": { "type": "array", "items": { "type": "string" }, "description": "Qué copiar, en orden: \"src/a.js\" (entero), \"src/a.js#Clase,funcion\" (con lo que necesiten), \"src/a.js#L10-40\" (líneas) o \"src/modulos/*.js\"" },
                            "on_conflict": { "type": "string", "enum": ["ask", "rename"], "description": "Si dos archivos usan el mismo nombre privado para cosas distintas: `ask` (por defecto) no escribe y te lo explica; `rename` da a cada uno un nombre propio" },
                            "rename": { "type": "array", "items": { "type": "string" }, "description": "Nombres que eliges tú: \"src/a.js#Nombre=NombreNuevo\"" }
                        },
                        "required": ["path", "from"]
                    }
                }
            }),
            "append_file" => json!({
                "type": "function",
                "function": {
                    "name": "append_file",
                    "description": "Añade texto al final de un archivo existente, sin reescribir lo anterior.",
                    "parameters": {
                        "type": "object",
                        "properties": {
                            "path": { "type": "string", "description": "Ruta del archivo" },
                            "content": { "type": "string", "description": "Texto que se añade al final" }
                        },
                        "required": ["path", "content"]
                    }
                }
            }),
            "apply_diff" => json!({
                "type": "function",
                "function": {
                    "name": "apply_diff",
                    "description": "Edita quirúrgicamente un archivo reemplazando el bloque `search` por `replace`. Puedes emitir de 2 a 4 llamadas `apply_diff` en un mismo turno para cambios cortos, independientes y no solapados en el mismo archivo.",
                    "parameters": {
                        "type": "object",
                        "properties": {
                            "path": { "type": "string", "description": "Ruta del archivo a modificar" },
                            "search": { "type": "string", "description": "Bloque exacto de líneas existentes a buscar" },
                            "replace": { "type": "string", "description": "Nuevo bloque de líneas que reemplazará a search" },
                            "replace_all": { "type": "boolean", "description": "Reemplazar todas las apariciones de search (default false)" }
                        },
                        "required": ["path", "search", "replace"]
                    }
                }
            }),
            "search_code" => json!({
                "type": "function",
                "function": {
                    "name": "search_code",
                    "description": "Busca texto o patrón en archivos del repositorio, con filtros opcionales por subcarpeta y extensión/glob. Da el total exacto de líneas que coinciden: úsalo para contar.",
                    "parameters": {
                        "type": "object",
                        "properties": {
                            "query": { "type": "string", "description": "Texto a buscar dentro de los archivos" },
                            "subdir": { "type": "string", "description": "Subdirectorio relativo opcional (ej. 'src' o 'cowork_mobile')" },
                            "glob": { "type": "string", "description": "Patrón opcional de nombre/ruta (ej. '*.rs', '*.ts', '*auth*')" },
                            "regex": { "type": "boolean", "description": "Interpretar query como expresión regular (default false)" },
                            "case_sensitive": { "type": "boolean", "description": "Distinguir mayúsculas (default: solo si query contiene mayúsculas)" }
                        },
                        "required": ["query"]
                    }
                }
            }),
            "find_files" => json!({
                "type": "function",
                "function": {
                    "name": "find_files",
                    "description": "Encuentra archivos por nombre o patrón glob (ej. '*.rs', '*config*') en todo el repositorio.",
                    "parameters": {
                        "type": "object",
                        "properties": {
                            "pattern": { "type": "string", "description": "Patrón glob o subcadena del archivo/ruta (ej. '*.rs', 'SKILL.md', '*relay*')" },
                            "subdir": { "type": "string", "description": "Subdirectorio relativo opcional (default '.')" }
                        },
                        "required": ["pattern"]
                    }
                }
            }),
            "project_memory" => json!({
                "type": "function",
                "function": {
                    "name": "project_memory",
                    "description": "Lee o actualiza la memoria persistente del proyecto (.harness/MEMORY.md) para recordar convenciones entre sesiones.",
                    "parameters": {
                        "type": "object",
                        "properties": {
                            "action": { "type": "string", "description": "Operación: 'read', 'append' o 'replace'" },
                            "content": { "type": "string", "description": "Nota breve y factual a guardar (para 'append' o 'replace')" }
                        },
                        "required": ["action"]
                    }
                }
            }),
            "clarify" => json!({
                "type": "function",
                "function": {
                    "name": "clarify",
                    "description": "Pausa y solicita una aclaración breve al usuario (con opciones sugeridas) antes de tomar una decisión ambigua.",
                    "parameters": {
                        "type": "object",
                        "properties": {
                            "question": { "type": "string", "description": "Pregunta puntual y concisa para el usuario" },
                            "options": {
                                "type": "array",
                                "items": { "type": "string" },
                                "description": "Lista corta opcional de opciones recomendadas (2-4)"
                            }
                        },
                        "required": ["question"]
                    }
                }
            }),
            "shell_exec" => json!({
                "type": "function",
                "function": {
                    "name": "shell_exec",
                    "description": if cfg!(target_os = "windows") {
                        "Ejecuta un comando en Windows PowerShell (usa ';' para encadenar, NO '&&') con truncamiento inteligente de logs."
                    } else {
                        "Ejecuta un comando en shell Unix/Linux (sh -c) con truncamiento inteligente de logs."
                    },
                    "parameters": {
                        "type": "object",
                        "properties": {
                            "command": { "type": "string", "description": "Comando a ejecutar en el shell nativo del sistema" },
                            "timeout_secs": { "type": "integer", "description": "Timeout opcional en segundos (default de la config)" }
                        },
                        "required": ["command"]
                    }
                }
            }),
            "git_checkpoint" => json!({
                "type": "function",
                "function": {
                    "name": "git_checkpoint",
                    "description": "Crea un punto de restauración en Git antes de cambios críticos.",
                    "parameters": {
                        "type": "object",
                        "properties": {
                            "label": { "type": "string", "description": "Etiqueta descriptiva del checkpoint" }
                        },
                        "required": ["label"]
                    }
                }
            }),
            "bg_start" => json!({
                "type": "function",
                "function": {
                    "name": "bg_start",
                    "description": "Inicia un servidor o proceso en segundo plano sin bloquear la terminal (redirige salida a .harness/bg_logs/).",
                    "parameters": {
                        "type": "object",
                        "properties": {
                            "name": { "type": "string", "description": "Identificador corto del proceso (ej. web_server, dev_app)" },
                            "command": { "type": "string", "description": "Comando a ejecutar en segundo plano" }
                        },
                        "required": ["name", "command"]
                    }
                }
            }),
            "serve_folder" => json!({
                "type": "function",
                "function": {
                    "name": "serve_folder",
                    "description": "Sirve una carpeta (o un HTML) del workspace por HTTP y devuelve su URL local, lista para abrir en el navegador. Úsala para páginas estáticas en vez de montar un servidor.",
                    "parameters": {
                        "type": "object",
                        "properties": {
                            "path": { "type": "string", "description": "Carpeta o archivo HTML, relativo al workspace" }
                        },
                        "required": ["path"]
                    }
                }
            }),
            "bg_logs" => json!({
                "type": "function",
                "function": {
                    "name": "bg_logs",
                    "description": "Consulta las últimas líneas del log de un proceso en segundo plano iniciado con bg_start.",
                    "parameters": {
                        "type": "object",
                        "properties": {
                            "name": { "type": "string", "description": "Identificador del proceso" },
                            "tail_lines": { "type": "integer", "description": "Cantidad de líneas finales a leer (default 50)" }
                        },
                        "required": ["name"]
                    }
                }
            }),
            "bg_kill" => json!({
                "type": "function",
                "function": {
                    "name": "bg_kill",
                    "description": "Detiene un proceso en segundo plano por su nombre o PID.",
                    "parameters": {
                        "type": "object",
                        "properties": {
                            "name": { "type": "string", "description": "Identificador del proceso a terminar" },
                            "pid": { "type": "integer", "description": "PID opcional del proceso" }
                        },
                        "required": ["name"]
                    }
                }
            }),
            "list_skills" => json!({
                "type": "function",
                "function": {
                    "name": "list_skills",
                    "description": "Lista el catálogo compacto de Skills especializadas disponibles (SKILL.md).",
                    "parameters": {
                        "type": "object",
                        "properties": {}
                    }
                }
            }),
            "load_skill" => json!({
                "type": "function",
                "function": {
                    "name": "load_skill",
                    "description": "Carga bajo demanda el contenido completo de un archivo SKILL.md en el contexto actual.",
                    "parameters": {
                        "type": "object",
                        "properties": {
                            "skill_name": { "type": "string", "description": "Nombre de la skill a cargar (ej. rust-clean-arch, owasp-deep-audit, frontend-responsive-ui)" }
                        },
                        "required": ["skill_name"]
                    }
                }
            }),
            "web_rag" => json!({
                "type": "function",
                "function": {
                    "name": "web_rag",
                    "description": "Busca en la web (`query`) o lee una página (`url`), con sus enlaces. Con las dos, va a lo que buscas dentro de esa página.",
                    "parameters": {
                        "type": "object",
                        "properties": {
                            "query": { "type": "string", "description": "Qué buscar" },
                            "url": { "type": "string", "description": "Dirección de la página" },
                            "page": { "type": "integer", "description": "Con `url`: parte a leer si es larga" },
                            "max_chars": { "type": "integer", "description": "Límite máximo de caracteres (default 5000)" }
                        }
                    }
                }
            }),
            "vision_inspect" => json!({
                "type": "function",
                "function": {
                    "name": "vision_inspect",
                    "description": "Abre una URL o archivo .html en un navegador headless con el viewport emulado, MIDE la página (scroll horizontal, elementos desbordados, contraste WCAG, anclas rotas, errores de consola), guarda la captura y, si hay modelo multimodal, añade un dictamen visual. Si devuelve `[ERROR vision_inspect: SIN ANÁLISIS VISUAL]`, ningún modelo vio la imagen: usa solo las mediciones. También acepta una imagen .png/.jpg existente.",
                    "parameters": {
                        "type": "object",
                        "properties": {
                            "target": { "type": "string", "description": "URL (http://...), ruta a archivo .html local o ruta a imagen .png/.jpg" },
                            "viewport": { "type": "string", "description": "Viewport configurado (por defecto: mobile 375x812, tablet 768x1024, desktop 1440x900) o dimensiones ANCHOxALTO, p. ej. 390x844" },
                            "prompt": { "type": "string", "description": "Pregunta o aspecto visual específico a inspeccionar" }
                        },
                        "required": ["target"]
                    }
                }
            }),
            "git_diff" => json!({
                "type": "function",
                "function": {
                    "name": "git_diff",
                    "description": "Inspecciona el estado actual de Git (`git status --short` y `git diff`) para auto-revisión o auditoría de cambios.",
                    "parameters": {
                        "type": "object",
                        "properties": {
                            "path": { "type": "string", "description": "Ruta opcional de un archivo específico para ver su diff" }
                        }
                    }
                }
            }),
            "git_rollback" => json!({
                "type": "function",
                "function": {
                    "name": "git_rollback",
                    "description": "Restaura el workspace a un checkpoint Git (por defecto el más reciente), incluidos archivos nuevos.",
                    "parameters": {
                        "type": "object",
                        "properties": {
                            "checkpoint": { "type": "string", "description": "Ref o hash opcional del checkpoint (el que indica el reporte del subagente)" }
                        }
                    }
                }
            }),
            _ => continue,
        };
        schemas.push(schema);
    }

    schemas
}

/// Ejecuta una herramienta para el agente de `ctx`. Punto único de control:
/// lista de permitidas → sandbox de rutas → permisos → ejecución.
pub async fn execute_tool(ctx: &ToolCtx<'_>, tool_name: &str, raw_args: &str) -> ToolOutput {
    if !ctx.allowed.iter().any(|t| t == tool_name) {
        return ToolOutput::err(format!(
            "[ERROR]: `{}` no está permitida para `{}`. Herramientas disponibles: {}. Para terminar no hace falta ninguna: escribe tu respuesta como texto.",
            tool_name,
            ctx.agent,
            ctx.allowed.join(", ")
        ));
    }
    let args: Value = match args::normalize(tool_name, raw_args, &[]) {
        Ok(fixed) => serde_json::from_str(&fixed).unwrap_or_else(|_| json!({})),
        Err(e) => return ToolOutput::err(e),
    };
    if let Some(why) = args["path"].as_str().filter(|_| is_edit_tool(tool_name)).and_then(documents::not_writable) {
        return ToolOutput::err(why);
    }
    let max_chars = ctx.config.context_budget.max_shell_output_chars;

    match tool_name {
        "update_plan" => {
            let content = args["plan_markdown"].as_str().unwrap_or("");
            if content.trim().is_empty() {
                return ToolOutput::err("[ERROR]: `plan_markdown` vacío");
            }
            let plan_file = ctx.workspace.join(".harness").join("PLAN.md");
            match fsutil::atomic_write(&plan_file, content.as_bytes()) {
                Ok(_) => ToolOutput::ok(format!("[OK] Plan actualizado en {}", plan_file.display())),
                Err(e) => ToolOutput::err(format!("[ERROR escribiendo PLAN.md]: {}", e)),
            }
        }
        "list_files" | "find_files" => {
            let sub = args["subdir"].as_str().unwrap_or(".").to_string();
            let root = match ctx.resolve(&sub, Access::Read) {
                Ok(p) => p,
                Err(e) => return ToolOutput::err(e),
            };
            let pattern = if tool_name == "find_files" {
                Some(args["pattern"].as_str().unwrap_or("*").trim().to_string())
            } else {
                None
            };
            let ws = ctx.workspace.to_path_buf();
            let depth = if pattern.is_some() { 12 } else { 4 };
            let text = tokio::task::spawn_blocking(move || {
                let mut files = Vec::new();
                for path in walk_files(&root, depth) {
                    let rel = sandbox::display_rel(&ws, &path);
                    if let Some(p) = &pattern {
                        if !glob_matches(p, &rel) {
                            continue;
                        }
                    }
                    files.push(rel);
                    if files.len() >= 150 {
                        files.push(
                            if pattern.is_some() { "... (truncado a 150 resultados)" } else { "... (truncado a 150 archivos)" }.into(),
                        );
                        break;
                    }
                }
                if files.is_empty() {
                    match &pattern {
                        Some(p) => format!("No se encontraron archivos para '{}'", p),
                        None => "No se encontraron archivos.".to_string(),
                    }
                } else {
                    files.join("\n")
                }
            })
            .await
            .unwrap_or_else(|e| format!("[ERROR listando]: {}", e));
            ToolOutput::from_text(text)
        }
        "read_file" => {
            let Some(p_str) = args["path"].as_str() else {
                return ToolOutput::err("[ERROR]: Falta el parámetro 'path'");
            };
            let file_path = match ctx.resolve(p_str, Access::Read) {
                Ok(p) => p,
                Err(e) => return ToolOutput::err(e),
            };
            let start = args["start_line"].as_u64().unwrap_or(1).max(1) as usize;
            let limits = ReadLimits::for_context(ctx.context_tokens());
            let end_req = args["end_line"].as_u64().map_or(start.saturating_add(limits.lines - 1), |e| e as usize);
            ToolOutput::from_text(read_file_numbered(&file_path, &file_path.display().to_string(), start, end_req, &limits))
        }
        "write_file" | "append_file" => {
            let Some(p_str) = args["path"].as_str() else {
                return ToolOutput::err("[ERROR]: Falta el parámetro 'path'");
            };
            let Some(content) = args["content"].as_str() else {
                return ToolOutput::err(
                    "[ERROR]: Falta 'content' (no se escribió nada para no vaciar el archivo). Reenvía la llamada completa.",
                );
            };
            let file_path = match ctx.resolve(p_str, Access::Write) {
                Ok(p) => p,
                Err(e) => return ToolOutput::err(e),
            };
            let rel = ctx.rel(&file_path);
            if let Err(e) = sandbox::enforce(sandbox::classify_write(), ctx.approval(tool_name, &rel)).await {
                return ToolOutput::err(e);
            }
            let existing = fsutil::read_text(&file_path);
            let note = existing.as_ref().map_or("", |o| fsutil::encoding_note(o, content));
            let bytes = match existing {
                Ok(orig) if tool_name == "append_file" => {
                    let sep = if orig.content.is_empty() || orig.content.ends_with('\n') || content.starts_with('\n') { "" } else { "\n" };
                    fsutil::encode_like(&orig, &format!("{}{}{}", orig.content, sep, content.replace("\r\n", "\n")))
                }
                Err(e) if tool_name == "append_file" && file_path.exists() => {
                    return ToolOutput::err(format!("[ERROR leyendo {}]: {}; no se añadió nada.", rel, e));
                }
                Ok(orig) => fsutil::encode_like(&orig, &content.replace("\r\n", "\n")),
                Err(_) => content.as_bytes().to_vec(),
            };
            match fsutil::atomic_write(&file_path, &bytes) {
                Ok(_) => {
                    let diag = diagnostics::run_post_edit_diagnostics(ctx.workspace, &file_path).await;
                    ToolOutput::ok(format!(
                        "[OK] {}: {} (el archivo tiene {} líneas, {} bytes; acaba en «{}»){}\n{}",
                        if tool_name == "append_file" { "Texto añadido" } else { "Archivo escrito" },
                        file_path.display(),
                        fsutil::decode_text(bytes.clone()).map_or(0, |(t, _)| t.lines().count()),
                        bytes.len(),
                        ending(content),
                        note,
                        diag
                    ))
                    .mutated()
                }
                Err(e) => ToolOutput::err(format!("[ERROR escribiendo {}]: {}", file_path.display(), e)),
            }
        }
        "apply_diff" => apply_diff_tool(ctx, &args).await,
        "copy_code" => copy_code_tool(ctx, &args).await,
        "search_code" => {
            let Some(q) = args["query"].as_str().map(|s| s.to_string()) else {
                return ToolOutput::err("[ERROR]: Falta 'query'");
            };
            let root = match ctx.resolve(args["subdir"].as_str().unwrap_or("."), Access::Read) {
                Ok(p) => p,
                Err(e) => return ToolOutput::err(e),
            };
            let glob = args["glob"].as_str().unwrap_or("").trim().to_string();
            let is_regex = args["regex"].as_bool().unwrap_or(false);
            let case_sensitive = args["case_sensitive"]
                .as_bool()
                .unwrap_or_else(|| q.chars().any(|c| c.is_uppercase()));
            let pattern = if is_regex { q.clone() } else { regex::escape(&q) };
            let re = match RegexBuilder::new(&pattern).case_insensitive(!case_sensitive).build() {
                Ok(r) => r,
                Err(e) => return ToolOutput::err(format!("[ERROR regex]: {}", e)),
            };
            // Un patrón escrito sin activar `regex` no aparece tal cual, y «sin coincidencias» sería falso
            let looks_like_pattern = !is_regex && [".*", ".+", "|", "^", "$", "\\", "["].iter().any(|p| q.contains(p));
            let as_pattern = looks_like_pattern
                .then(|| RegexBuilder::new(&q).case_insensitive(!case_sensitive).build().ok())
                .flatten();
            let ws = ctx.workspace.to_path_buf();
            let text = tokio::task::spawn_blocking(move || {
                let literal = search_files(&ws, &root, &re, &glob, &q);
                let retry = as_pattern.filter(|_| literal.starts_with(NO_MATCHES)).map(|p| search_files(&ws, &root, &p, &glob, &q));
                match retry.filter(|t| !t.starts_with(NO_MATCHES)) {
                    Some(t) => format!("{}\n[Interpretado como expresión regular: el texto literal no aparece]", t),
                    None => literal,
                }
            })
                .await
                .unwrap_or_else(|e| format!("[ERROR búsqueda]: {}", e));
            ToolOutput::from_text(text)
        }
        "shell_exec" => {
            let Some(cmd_str) = args["command"].as_str() else {
                return ToolOutput::err("[ERROR]: Falta 'command'");
            };
            if let Err(e) =
                sandbox::enforce(sandbox::classify_command(cmd_str, ctx.workspace), ctx.approval("shell_exec", cmd_str)).await
            {
                return ToolOutput::err(e);
            }
            let default_t = ctx.config.context_budget.shell_timeout_seconds.max(5);
            let timeout = args["timeout_secs"]
                .as_u64()
                .unwrap_or(default_t)
                .clamp(1, default_t * 4);
            let mut cmd = proc::shell_command(cmd_str);
            cmd.current_dir(ctx.workspace);
            match proc::run(cmd, Duration::from_secs(timeout), max_chars.max(1000) * 3).await {
                Ok(o) => {
                    let mut combined = format!(
                        "Exit Code: {}\nSTDOUT:\n{}\nSTDERR:\n{}",
                        o.code.unwrap_or(-1),
                        o.stdout.trim(),
                        o.stderr.trim()
                    );
                    if o.timed_out {
                        combined.push_str(&format!(
                            "\n[TIMEOUT tras {}s: proceso terminado. Para servidores usa `bg_start`.]",
                            timeout
                        ));
                    }
                    ToolOutput {
                        text: compact_log_output(&combined, max_chars),
                        ok: o.code == Some(0),
                        mutated: o.code == Some(0),
                    }
                }
                Err(e) => ToolOutput::err(format!("[ERROR ejecutando comando]: {}", e)),
            }
        }
        "git_checkpoint" => {
            let label = args["label"].as_str().unwrap_or("manual-checkpoint");
            match checkpoint::create_git_checkpoint(ctx.workspace, label).await {
                Some(ck) => ToolOutput::ok(format!("[OK] Git Checkpoint creado: {}", ck.commit)),
                None => ToolOutput::err("[ERROR git_checkpoint]: no se creó (no es un repo Git, o Git devolvió un error)"),
            }
        }
        "git_rollback" => {
            let target = args["checkpoint"].as_str();
            if let Err(e) = sandbox::enforce(
                sandbox::classify_action(),
                ctx.approval("git_rollback", target.unwrap_or("último checkpoint")),
            )
            .await
            {
                return ToolOutput::err(e);
            }
            ToolOutput::from_text(checkpoint::rollback(ctx.workspace, target).await).mutated()
        }
        "git_diff" => {
            let file_filter = args["path"].as_str().unwrap_or("").trim().to_string();
            if !file_filter.is_empty() {
                if let Err(e) = ctx.resolve(&file_filter, Access::Read) {
                    return ToolOutput::err(e);
                }
            }
            let t = Duration::from_secs(30);
            let status_args = ["-c", "core.quotePath=false", "status", "--short", "--untracked-files=all", "--", "."];
            let status = match proc::run_args("git", &status_args, ctx.workspace, t).await {
                Ok(o) if o.code == Some(0) => o.stdout,
                Ok(o) => return ToolOutput::err(format!("[ERROR git_diff]: {}", o.stderr.trim())),
                Err(e) => return ToolOutput::err(format!("[ERROR git_diff]: no se pudo ejecutar git: {}", e)),
            };
            let mut diff_args = vec!["-c", "core.quotePath=false", "diff", "--"];
            diff_args.push(if file_filter.is_empty() { "." } else { file_filter.as_str() });
            let diff = proc::run_args("git", &diff_args, ctx.workspace, t)
                .await
                .map(|o| o.stdout)
                .unwrap_or_default();
            let combined = format!(
                "[GIT STATUS]:\n{}\n\n[GIT DIFF]:\n{}",
                if status.trim().is_empty() { "(Limpio)" } else { status.trim() },
                if diff.trim().is_empty() { "(Sin diferencias en archivos rastreados)" } else { diff.trim() }
            );
            ToolOutput::ok(compact_log_output(&combined, max_chars.max(6000)))
        }
        "bg_start" => {
            let cmd_str = args["command"].as_str().unwrap_or("");
            if let Err(e) =
                sandbox::enforce(sandbox::classify_command(cmd_str, ctx.workspace), ctx.approval("bg_start", cmd_str)).await
            {
                return ToolOutput::err(e);
            }
            ToolOutput::from_text(bg_process::tool_bg_start(&args, ctx.workspace).await).mutated()
        }
        "serve_folder" => {
            ToolOutput::from_text(static_server::tool_serve_folder(args["path"].as_str().unwrap_or("."), ctx.workspace).await)
        }
        "bg_logs" => ToolOutput::from_text(bg_process::tool_bg_logs(&args, ctx.workspace)),
        "bg_kill" => ToolOutput::from_text(bg_process::tool_bg_kill(&args, ctx.workspace)),
        "list_skills" => ToolOutput::ok(format_skills_catalog(ctx.workspace)),
        "load_skill" => {
            let skill_name = args["skill_name"].as_str().unwrap_or("");
            ToolOutput::from_text(load_skill_body(ctx.workspace, skill_name))
        }
        "web_rag" => ToolOutput::from_text(
            web_rag::tool_web_rag(&args, &ctx.config.permissions.allowed_private_hosts, &ctx.config.web, &ctx.config.vision.browser_path).await,
        ),
        "vision_inspect" => {
            let extra = ctx.extra_read();
            ToolOutput::from_text(
                vision_cdp::tool_vision_inspect(
                    &args,
                    ctx.workspace,
                    &ctx.config.server,
                    &ctx.config.vision,
                    ctx.config.agents.get(ctx.agent).map(|a| a.model.as_str()),
                    Some(&extra),
                )
                .await,
            )
        }
        "project_memory" => ToolOutput::from_text(handle_project_memory(ctx.workspace, &args)),
        "clarify" => {
            let question = args["question"].as_str().unwrap_or("").trim();
            if question.is_empty() {
                return ToolOutput::err("[ERROR]: Falta el parámetro 'question'");
            }
            let options: Vec<String> = args["options"]
                .as_array()
                .map(|arr| {
                    arr.iter()
                        .filter_map(|v| v.as_str().map(|s| s.trim().to_string()))
                        .filter(|s| !s.is_empty())
                        .take(6)
                        .collect()
                })
                .unwrap_or_default();
            ToolOutput::ok(tui_hud::request_clarification(question, &options).await)
        }
        "delegate_subagent" => ToolOutput::err("[ERROR]: delegate_subagent solo lo despacha el orquestador."),
        _ => ToolOutput::err(format!("[ERROR]: Herramienta '{}' aún no implementada o no reconocida.", tool_name)),
    }
}

async fn apply_diff_tool(ctx: &ToolCtx<'_>, args: &Value) -> ToolOutput {
    let Some(p_str) = args["path"].as_str() else {
        return ToolOutput::err("[ERROR]: Falta el parámetro 'path'");
    };
    let (Some(search), Some(replace)) = (args["search"].as_str(), args["replace"].as_str()) else {
        return ToolOutput::err("[ERROR apply_diff]: faltan `search` y/o `replace`.");
    };
    let replace_all = args["replace_all"].as_bool().unwrap_or(false);
    let file_path = match ctx.resolve(p_str, Access::Write) {
        Ok(p) => p,
        Err(e) => return ToolOutput::err(e),
    };
    let rel = ctx.rel(&file_path);
    let original = match fsutil::read_text(&file_path) {
        Ok(t) => t,
        Err(e) => return ToolOutput::err(format!("[ERROR]: No se pudo abrir {}: {}", file_path.display(), e)),
    };

    let (updated, kind, count) = match fsutil::apply_search_replace(&original.content, search, replace, replace_all) {
        Ok(v) => v,
        Err(DiffError::EmptySearch) => {
            return ToolOutput::err(
                "[ERROR apply_diff]: `search` vacío. Incluye líneas existentes como ancla (y repítelas en `replace`), o usa write_file para archivos nuevos.",
            )
        }
        Err(DiffError::Ambiguous(lines)) => {
            return ToolOutput::err(format!(
                "[ERROR apply_diff]: El bloque `search` aparece {} veces en {} (líneas {:?}). Añade líneas de contexto para que sea único o usa `replace_all: true`.",
                lines.len(),
                file_path.display(),
                lines
            ))
        }
        Err(DiffError::NotFound) => {
            let hint = find_closest_snippet(&original.content, &search.replace("\r\n", "\n"))
                .map(|s| format!("\nFragmento más cercano en el archivo actual:\n{}", s))
                .unwrap_or_default();
            return ToolOutput::err(format!(
                "[ERROR apply_diff]: El bloque `search` no coincide exactamente en {}. Verifica indentación/contexto antes de reintentar.{}",
                file_path.display(),
                hint
            ));
        }
    };

    if let Err(e) = sandbox::enforce(sandbox::classify_write(), ctx.approval("apply_diff", &rel)).await {
        return ToolOutput::err(e);
    }
    match fsutil::atomic_write(&file_path, &fsutil::encode_like(&original, &updated)) {
        Ok(_) => {
            let diag = diagnostics::run_post_edit_diagnostics(ctx.workspace, &file_path).await;
            let note = match (kind, count) {
                (DiffMatch::Whitespace, _) => " (coincidencia flexible por espacios; re-indentado)".to_string(),
                (DiffMatch::Exact, n) if n > 1 => format!(" ({} reemplazos)", n),
                _ => String::new(),
            };
            let note = note + fsutil::encoding_note(&original, &updated);
            ToolOutput::ok(format!("[OK] Diff aplicado quirúrgicamente en {}{}\n{}", file_path.display(), note, diag)).mutated()
        }
        Err(e) => ToolOutput::err(format!("[ERROR guardando diff en {}]: {}", file_path.display(), e)),
    }
}

/// Cuánto devuelve `read_file` de una vez, según el contexto del agente. Con una ventana amplia, leer
/// por trozos o con las líneas cortadas cuesta más pasos que leer el archivo entero.
struct ReadLimits {
    lines: usize,
    line_chars: usize,
    total_chars: usize,
}

impl ReadLimits {
    fn for_context(tokens: usize) -> Self {
        let wide = tokens >= 24_000;
        Self {
            lines: if wide { 2000 } else { 200 },
            line_chars: if wide { 4000 } else { 800 },
            total_chars: (tokens * 6 / 10).clamp(16_000, 48_000),
        }
    }
}

/// Final de lo escrito, en una línea: si el texto se cortó por el camino, el modelo lo ve enseguida.
fn ending(content: &str) -> String {
    let flat: Vec<char> = content.trim_end().chars().collect();
    flat[flat.len().saturating_sub(60)..].iter().collect::<String>().replace(['\n', '\r'], "⏎")
}

/// Texto de un archivo y, si es un documento de oficina, qué es y cómo está repartido.
pub fn text_of(path: &Path) -> Result<(String, Option<String>), String> {
    if documents::Kind::of(&path.to_string_lossy()).is_some() {
        return documents::read(path).map(|d| (d.text.clone(), Some(d.outline())));
    }
    fsutil::read_text(path).map(|t| (t.content, None)).map_err(|e| e.to_string())
}

/// Lo que ocupa al leerlo: un Word con fotos pesa megas y puede tener una página de texto.
pub fn text_bytes(path: &Path) -> Option<u64> {
    if documents::Kind::of(&path.to_string_lossy()).is_some() {
        return documents::read(path).ok().map(|d| d.text.len() as u64);
    }
    fs::metadata(path).ok().map(|m| m.len())
}

fn read_file_numbered(file_path: &Path, rel: &str, start: usize, end_req: usize, limits: &ReadLimits) -> String {
    let (text, about) = match text_of(file_path) {
        Ok(t) => t,
        Err(e) => return format!("[ERROR leyendo {}]: {}", rel, e),
    };
    let lines: Vec<&str> = text.lines().collect();
    let total = lines.len();
    if total == 0 {
        return format!("Archivo: {} (Mostrando líneas 0..0 de 0)\n", rel);
    }
    let s_idx = (start - 1).min(total.saturating_sub(1));
    let e_idx = end_req.max(s_idx + 1).min(total);
    let mut out = format!("Archivo: {} (Mostrando líneas {}..{} de {})\n", rel, s_idx + 1, e_idx, total);
    if let Some(about) = about {
        out.push_str(&about);
        out.push('\n');
    }
    for (k, line) in lines[s_idx..e_idx].iter().enumerate() {
        let shown: String = if line.chars().count() > limits.line_chars {
            let head: String = line.chars().take(limits.line_chars).collect();
            format!("{}…[+{} chars]", head, line.chars().count() - limits.line_chars)
        } else {
            (*line).to_string()
        };
        out.push_str(&format!("{:4} | {}\n", s_idx + k + 1, shown));
        if out.len() > limits.total_chars {
            out.push_str(&format!(
                "... [corte por tamaño: sigue con start_line {}]\n",
                s_idx + k + 2
            ));
            break;
        }
    }
    out
}

/// Recorre archivos respetando `.gitignore` (mismo motor que ripgrep) y excluyendo
/// directorios pesados aunque no haya `.gitignore`.
fn walk_files(root: &Path, max_depth: usize) -> impl Iterator<Item = PathBuf> {
    ignore::WalkBuilder::new(root)
        .max_depth(Some(max_depth))
        .hidden(false)
        .require_git(false)
        .filter_entry(|e| {
            let name = e.file_name().to_string_lossy();
            !matches!(
                name.as_ref(),
                ".git" | "target" | "node_modules" | "__pycache__" | ".venv" | "venv" | "dist" | "build" | ".harness" | ".next"
            )
        })
        .build()
        .flatten()
        .filter(|e| e.file_type().map(|t| t.is_file()).unwrap_or(false))
        .map(|e| e.into_path())
}

/// `true` solo si `term` no está en ningún nombre ni contenido de archivo del proyecto. Ante la duda, `false`.
pub(crate) fn absent_from_project(workspace: &Path, term: &str) -> bool {
    let lower = term.to_lowercase();
    let named = ignore::WalkBuilder::new(workspace)
        .build()
        .flatten()
        .filter_map(|e| e.path().strip_prefix(workspace).ok().map(|p| p.to_string_lossy().to_lowercase()))
        .any(|p| p.contains(&lower));
    let Ok(re) = regex::RegexBuilder::new(&regex::escape(term)).case_insensitive(true).build() else { return false };
    !named && search_files(workspace, workspace, &re, "", term).trim() == format!("Sin coincidencias para '{}'", term)
}

const NO_MATCHES: &str = "Sin coincidencias para";

fn search_files(workspace: &Path, root: &Path, re: &Regex, glob: &str, query: &str) -> String {
    const MAX_MATCHES: usize = 50;
    // Hasta aquí se cuentan de un vistazo; con más, el total lo pone el programa
    const COUNTED_AT_A_GLANCE: usize = 5;
    const MAX_FILE_BYTES: u64 = 1_500_000;
    let mut matches = Vec::new();
    let mut too_big: Vec<String> = Vec::new();
    // Convertir una carpeta llena de documentos puede tardar: lo que no dé tiempo se dice
    const DOCUMENTS_TIME: std::time::Duration = std::time::Duration::from_secs(6);
    let mut converting = std::time::Duration::ZERO;
    let mut unread: Vec<String> = Vec::new();
    let (mut total, mut files) = (0usize, 0usize);
    for path in walk_files(root, 25) {
        let rel = sandbox::display_rel(workspace, &path);
        if !glob.is_empty() && !glob_matches(glob, &rel) {
            continue;
        }
        let doc;
        let content = if documents::Kind::of(&rel).is_some() {
            if converting >= DOCUMENTS_TIME && !documents::is_ready(&path) {
                unread.push(rel);
                continue;
            }
            let t0 = std::time::Instant::now();
            let read = documents::read(&path);
            converting += t0.elapsed();
            let Ok(d) = read else {
                unread.push(rel);
                continue;
            };
            doc = d;
            std::borrow::Cow::Borrowed(doc.text.as_str())
        } else {
            if fs::metadata(&path).map(|m| m.len() > MAX_FILE_BYTES).unwrap_or(true) {
                too_big.push(rel);
                continue;
            }
            let Ok(bytes) = fs::read(&path) else { continue };
            // Un byte suelto mal escrito no debe ocultar el archivo: daría un «sin coincidencias» falso
            let damaged = (!fsutil::is_probably_binary(&bytes) && std::str::from_utf8(&bytes).is_err()).then(|| String::from_utf8_lossy(&bytes).into_owned());
            let Some(text) = fsutil::decode_text(bytes).ok().map(|(t, _)| t).or(damaged) else { continue };
            std::borrow::Cow::Owned(text)
        };
        let before = total;
        for (idx, line) in content.lines().enumerate() {
            if re.is_match(line) {
                total += 1;
                if matches.len() >= MAX_MATCHES {
                    continue;
                }
                let t = line.trim();
                let mut shown: String = t.chars().take(400).collect();
                if shown.len() < t.len() {
                    shown.push('…');
                }
                matches.push(format!("{}:{}: {}", rel, idx + 1, shown));
            }
        }
        files += usize::from(total > before);
    }
    let mut out = if matches.is_empty() { format!("{} '{}'", NO_MATCHES, query) } else { matches.join("\n") };
    if total > COUNTED_AT_A_GLANCE {
        out.push_str(&format!("\n[TOTAL EXACTO: {} líneas coinciden, en {} archivo(s)]", total, files));
    }
    if total > MAX_MATCHES {
        out.push_str(&format!(
            "\n[LISTA INCOMPLETA: solo las primeras {} coincidencias; hay más. Acota con `subdir`, `glob` o un `query` más preciso]",
            MAX_MATCHES
        ));
    }
    if !too_big.is_empty() {
        let names: Vec<&str> = too_big.iter().take(3).map(String::as_str).collect();
        out.push_str(&format!("\n[No se buscó en {} archivo(s) de más de 1,5 MB: {}]", too_big.len(), names.join(", ")));
    }
    if !unread.is_empty() {
        let names: Vec<&str> = unread.iter().take(3).map(String::as_str).collect();
        out.push_str(&format!("\n[No se buscó en {} documento(s), ilegibles o sin tiempo: {}. Acota con `glob` o ábrelos con `read_file`]", unread.len(), names.join(", ")));
    }
    out
}

/// Devuelve instrucciones breves del entorno OS y shell activo (Windows PowerShell vs Linux sh/bash)
pub fn runtime_os_shell_hint() -> &'static str {
    if cfg!(target_os = "windows") {
        "[Entorno OS: Windows | Shell: PowerShell] Reglas de terminal: NO uses `&&` ni `||` (PowerShell los rechaza); encadena comandos con `;`. Usa sintaxis PowerShell (`Get-ChildItem`, `New-Item -ItemType Directory -Force`, `where.exe`). Nota: `write_file` crea directorios padre automáticamente."
    } else {
        "[Entorno OS: Linux/Unix | Shell: sh/bash] Reglas de terminal: Puedes usar `&&`, `;`, `mkdir -p`, `ls`, `which`, `ss`. Nota: `write_file` crea directorios padre automáticamente."
    }
}

/// Smart Log Compactor: Si la salida supera `max_chars`, conserva la cabecera y el bloque final (donde vive el Traceback/Error)
pub fn compact_log_output(raw: &str, max_chars: usize) -> String {
    let total_chars = raw.chars().count();
    if total_chars <= max_chars {
        return raw.to_string();
    }
    let head_len = max_chars / 3;
    let tail_len = max_chars - head_len;
    let head: String = raw.chars().take(head_len).collect();
    let tail: String = raw.chars().skip(total_chars.saturating_sub(tail_len)).collect();
    format!(
        "{}\n\n... [SMART LOG COMPACTOR: {} caracteres intermedios omitidos para proteger la KV Cache] ...\n\n{}",
        head,
        total_chars.saturating_sub(max_chars),
        tail
    )
}

const MAX_PROJECT_MEMORY_CHARS: usize = 4000;

/// Lo que se buscó en todo el proyecto sin encontrar ni una coincidencia.
pub fn no_match(tool: &str, raw_args: &str, output: &str) -> Option<String> {
    if tool != "search_code" || !output.starts_with(NO_MATCHES) {
        return None;
    }
    let args: Value = serde_json::from_str(raw_args).ok()?;
    let limited = args.as_object()?.iter().any(|(k, v)| k != "query" && v.as_str().is_some_and(|s| !s.trim().is_empty()));
    args["query"].as_str().filter(|q| !limited && !q.trim().is_empty()).map(|q| q.trim().chars().take(50).collect())
}

fn string_list(v: &Value) -> Vec<String> {
    match v {
        Value::String(s) => s.lines().map(|l| l.trim().to_string()).filter(|l| !l.is_empty()).collect(),
        Value::Array(a) => a.iter().filter_map(|x| x.as_str()).map(|s| s.trim().to_string()).filter(|s| !s.is_empty()).collect(),
        _ => Vec::new(),
    }
}

/// Archivos de los que copia una llamada a `copy_code`, en orden. Una carpeta o un patrón dan todos los suyos.
pub fn copy_sources(workspace: &Path, args: &Value) -> Result<Vec<(String, copy_code::Pick)>, String> {
    const MAX_SOURCES: usize = 200;
    let dest = args["path"].as_str().unwrap_or("").replace('\\', "/");
    let mut out = Vec::new();
    for raw in string_list(&args["from"]) {
        // «archivo#Nombre=Nuevo» es un cambio de nombre puesto en `from`: se copia el archivo entero
        let raw = if raw.contains('=') { raw.split('#').next().unwrap_or("").to_string() } else { raw };
        let (path, pick) = copy_code::parse_pick(&raw)?;
        let path = path.replace('\\', "/");
        let is_dir = workspace.join(&path).is_dir();
        if !is_dir && !path.contains('*') {
            out.push((path, pick));
            continue;
        }
        let base = if is_dir { path.trim_end_matches('/') } else { path.rsplit_once('/').map_or("", |p| p.0) };
        let mut found: Vec<String> = if base.contains('*') { walk_files(workspace, 25) } else { walk_files(&workspace.join(base), if is_dir { 1 } else { 25 }) }
            .map(|p| sandbox::display_rel(workspace, &p).replace('\\', "/"))
            .filter(|p| (is_dir || glob_matches(&path, p)) && !p.eq_ignore_ascii_case(dest.trim_start_matches("./")))
            .collect();
        found.sort();
        if found.is_empty() {
            return Err(format!("[ERROR copy_code]: «{}» no corresponde a ningún archivo; no se escribió nada.", raw));
        }
        out.extend(found.into_iter().map(|p| (p, pick.clone())));
    }
    if out.is_empty() {
        return Err("[ERROR copy_code]: falta `from`: una lista de archivos, por ejemplo [\"src/a.js\", \"src/b.js#Clase\"].".into());
    }
    if out.len() > MAX_SOURCES {
        return Err(format!("[ERROR copy_code]: son {} archivos; como mucho {} por llamada. No se escribió nada.", out.len(), MAX_SOURCES));
    }
    Ok(out)
}

/// `const BASE` → `BASE`: algunos modelos escriben la declaración en vez del nombre.
fn bare_name(s: &str) -> String {
    let mut words: Vec<&str> = s.split_whitespace().collect();
    while words.len() > 1 && matches!(words[0], "export" | "pub" | "async" | "const" | "let" | "var" | "class" | "function" | "def" | "fn" | "struct" | "enum" | "type") {
        words.remove(0);
    }
    words.join(" ")
}

/// Si se copian varios archivos de una carpeta, los de la misma clase que quedaron fuera: al escribir la
/// lista a mano es fácil olvidar uno.
fn left_out(sources: &[copy_code::Source], dest: &Path) -> Option<String> {
    const FEW: usize = 6;
    let first = &sources.first()?.path;
    let (dir, ext) = (first.parent()?, first.extension());
    if sources.len() < 3 || sources.iter().any(|s| s.path.parent() != Some(dir)) {
        return None;
    }
    let mut rest: Vec<String> = std::fs::read_dir(dir)
        .ok()?
        .flatten()
        .map(|f| f.path())
        .filter(|p| p.is_file() && p.extension() == ext && p.file_name() != dest.file_name() && !sources.iter().any(|s| s.path.file_name() == p.file_name()))
        .filter_map(|p| p.file_name().map(|n| n.to_string_lossy().into_owned()))
        .collect();
    rest.sort();
    (!rest.is_empty() && rest.len() <= FEW)
        .then(|| format!("OJO: en la misma carpeta también está {} y no iba en esta copia. Si lo necesitas, cópialo aparte al mismo destino.", rest.join(", ")))
}

async fn copy_code_tool(ctx: &ToolCtx<'_>, args: &Value) -> ToolOutput {
    let Some(p_str) = args["path"].as_str() else {
        return ToolOutput::err("[ERROR]: Falta el parámetro 'path'");
    };
    let dest = match ctx.resolve(p_str, Access::Write) {
        Ok(p) => p,
        Err(e) => return ToolOutput::err(e),
    };
    let rel = ctx.rel(&dest);
    let mut sources = Vec::new();
    let mut total = 0;
    for (label, pick) in match copy_sources(ctx.workspace, args) {
        Ok(s) => s,
        Err(e) => return ToolOutput::err(e),
    } {
        let path = match ctx.resolve(&label, Access::Read) {
            Ok(p) => p,
            Err(e) => return ToolOutput::err(e),
        };
        if path == dest {
            return ToolOutput::err(format!("[ERROR copy_code]: {} es a la vez origen y destino; no se escribió nada.", label));
        }
        match fsutil::read_text(&path) {
            Ok(t) => {
                total += t.content.len();
                sources.push(copy_code::Source { path, label, content: t.content, pick })
            }
            Err(_) if !path.exists() => {
                let ext = path.extension();
                let mut near: Vec<String> = path.parent().and_then(|d| std::fs::read_dir(d).ok()).into_iter().flatten().flatten()
                    .filter(|f| f.path().extension() == ext).map(|f| f.file_name().to_string_lossy().into_owned()).collect();
                near.sort();
                near.truncate(40);
                let near = if near.is_empty() { "ninguno parecido".to_string() } else { near.join(", ") };
                return ToolOutput::err(format!("[ERROR copy_code]: {} no existe; no se escribió nada. En esa carpeta hay: {}. Con un patrón (\"carpeta/*.js\") no hace falta nombrarlos.", label, near));
            }
            Err(e) => return ToolOutput::err(format!("[ERROR leyendo {}]: {}; no se escribió nada.", label, e)),
        }
    }
    if total > 8_000_000 {
        return ToolOutput::err("[ERROR copy_code]: los archivos suman más de 8 MB; no se escribió nada. Copia menos por llamada.");
    }
    let mut renames = Vec::new();
    let mut wanted = string_list(&args["rename"]);
    for f in string_list(&args["from"]) {
        if let Some((file, names)) = f.split_once('#').filter(|(_, n)| n.contains('=')) {
            wanted.extend(names.split(',').filter(|n| n.contains('=')).map(|n| format!("{}#{}", file, n)));
        }
    }
    for r in wanted {
        let parsed = r.split_once('#').and_then(|(f, n)| n.split_once('=').map(|(a, b)| (f.trim().replace('\\', "/"), bare_name(a), bare_name(b))));
        match parsed.filter(|(_, a, b)| !a.is_empty() && !b.is_empty() && b.chars().all(|c| c.is_alphanumeric() || c == '_' || c == '$')) {
            Some((_, a, b)) if a == b => {}
            Some(x) => renames.push(x),
            None => return ToolOutput::err(format!("[ERROR copy_code]: `rename` no entiende «{}»; usa «archivo#Nombre=NombreNuevo». No se escribió nada.", r)),
        }
    }
    let original = match fsutil::read_text(&dest) {
        Ok(t) => Some(t),
        Err(e) if dest.exists() => return ToolOutput::err(format!("[ERROR leyendo {}]: {}; no se escribió nada.", rel, e)),
        Err(_) => None,
    };
    let files = sources.len();
    let missing = left_out(&sources, &dest);
    let merged = copy_code::merge(copy_code::Request {
        dest: &dest,
        existing: original.as_ref().map(|t| t.content.as_str()),
        sources,
        auto_rename: args["on_conflict"].as_str() == Some("rename"),
        renames,
    });
    let merged = match merged {
        Ok(m) => m,
        Err(e) if e.contains("`on_conflict`") => {
            // La llamada ya escrita: un modelo pequeño se pierde si tiene que renombrar a mano
            let call = json!({ "path": rel.replace('\\', "/"), "from": args["from"], "on_conflict": "rename" });
            return ToolOutput::err(format!("{}\nNo hace falta leer los archivos. Llamada que lo resuelve: `copy_code` con {}", e, call));
        }
        Err(e) => return ToolOutput::err(e),
    };
    if original.as_ref().is_some_and(|o| o.content == merged.text) {
        return ToolOutput::ok(format!("[OK] {} ya tenía todo lo que pides copiar ({} líneas); no se cambió nada. Esa parte está hecha. {}", dest.display(), merged.text.lines().count(), merged.summary));
    }
    if let Err(e) = sandbox::enforce(sandbox::classify_write(), ctx.approval("copy_code", &rel)).await {
        return ToolOutput::err(e);
    }
    let bytes = original.as_ref().map_or_else(|| merged.text.as_bytes().to_vec(), |o| fsutil::encode_like(o, &merged.text));
    if let Err(e) = fsutil::atomic_write(&dest, &bytes) {
        return ToolOutput::err(format!("[ERROR escribiendo {}]: {}", dest.display(), e));
    }
    let diag = diagnostics::run_post_edit_diagnostics(ctx.workspace, &dest).await;
    let mut notes: Vec<String> = missing.into_iter().chain(merged.notes.iter().take(12).cloned()).collect();
    let extra = notes.len().saturating_sub(merged.notes.len().min(12));
    if merged.notes.len() + extra > notes.len() {
        notes.push(format!("… y {} aviso(s) más del mismo tipo.", merged.notes.len() + extra - notes.len()));
    }
    ToolOutput::ok(format!(
        "[OK] Copiado en {}: {} elemento(s) de {} archivo(s), exactos (el archivo tiene {} líneas). No hace falta que lo reescribas ni lo releas entero. {}\n{}{}{}",
        dest.display(),
        merged.copied,
        files,
        merged.text.lines().count(),
        merged.summary,
        notes.iter().map(|n| format!("- {}", n)).collect::<Vec<_>>().join("\n"),
        if notes.is_empty() { "" } else { "\n" },
        diag
    ))
    .mutated()
}

fn glob_matches(pattern: &str, rel_path: &str) -> bool {
    let pat = pattern.trim().replace('\\', "/");
    if pat.is_empty() || pat == "*" {
        return true;
    }
    let norm_path = rel_path.replace('\\', "/");
    let file_name = norm_path.rsplit('/').next().unwrap_or(&norm_path);
    let target = if pat.contains('/') { norm_path.as_str() } else { file_name };

    if !pat.contains('*') && !pat.contains('?') {
        return norm_path.to_lowercase().contains(&pat.to_lowercase());
    }

    let mut regex_str = String::from("(?i)^");
    let chars: Vec<char> = pat.chars().collect();
    let mut k = 0;
    while k < chars.len() {
        match chars[k] {
            '*' if k + 1 < chars.len() && chars[k + 1] == '*' => {
                regex_str.push_str(".*");
                k += 1;
                if k + 1 < chars.len() && chars[k + 1] == '/' {
                    k += 1;
                    regex_str.push_str("/?");
                }
            }
            '*' => regex_str.push_str("[^/]*"),
            '?' => regex_str.push('.'),
            other => regex_str.push_str(&regex::escape(&other.to_string())),
        }
        k += 1;
    }
    regex_str.push('$');
    Regex::new(&regex_str).map(|re| re.is_match(target)).unwrap_or(false)
}

fn handle_project_memory(workspace: &Path, args: &Value) -> String {
    let action = args["action"].as_str().unwrap_or("read").trim().to_lowercase();
    let mem_path = workspace.join(".harness").join("MEMORY.md");

    match action.as_str() {
        "read" => match fs::read_to_string(&mem_path) {
            Ok(raw) if !raw.trim().is_empty() => compact_log_output(raw.trim(), 2500),
            _ => "(Sin memoria persistente en .harness/MEMORY.md aún)".to_string(),
        },
        "append" => {
            let note = args["content"].as_str().unwrap_or("").trim();
            if note.is_empty() {
                return "[ERROR]: Falta 'content' para 'append'".to_string();
            }
            let existing = fs::read_to_string(&mem_path).unwrap_or_default();
            let entry = if note.starts_with('-') || note.starts_with('#') {
                note.to_string()
            } else {
                format!("- {}", note)
            };
            let mut updated = if existing.trim().is_empty() {
                format!("# Memoria Persistente del Proyecto\n\n{}\n", entry)
            } else {
                format!("{}\n{}\n", existing.trim_end(), entry)
            };
            if updated.chars().count() > MAX_PROJECT_MEMORY_CHARS {
                let total = updated.chars().count();
                let tail: String = updated
                    .chars()
                    .skip(total.saturating_sub(MAX_PROJECT_MEMORY_CHARS - 80))
                    .collect();
                updated = format!("# Memoria Persistente del Proyecto\n...\n{}", tail);
            }
            match fsutil::atomic_write(&mem_path, updated.as_bytes()) {
                Ok(_) => format!("[OK] Nota agregada a {}", mem_path.display()),
                Err(e) => format!("[ERROR escribiendo memoria]: {}", e),
            }
        }
        "replace" => {
            let content = args["content"].as_str().unwrap_or("").trim();
            if content.is_empty() {
                return "[ERROR]: Falta 'content' para 'replace'".to_string();
            }
            let bounded: String = content.chars().take(MAX_PROJECT_MEMORY_CHARS).collect();
            match fsutil::atomic_write(&mem_path, format!("{}\n", bounded).as_bytes()) {
                Ok(_) => format!("[OK] Memoria actualizada en {}", mem_path.display()),
                Err(e) => format!("[ERROR escribiendo memoria]: {}", e),
            }
        }
        _ => "[ERROR]: 'action' debe ser 'read', 'append' o 'replace'".to_string(),
    }
}

/// Región más cercana a un `search` fallido (~14 líneas numeradas) para que el modelo corrija.
fn find_closest_snippet(norm_orig: &str, norm_search: &str) -> Option<String> {
    let orig_lines: Vec<&str> = norm_orig.lines().collect();
    if orig_lines.is_empty() {
        return None;
    }
    let search_lines: Vec<&str> = norm_search
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .collect();
    if search_lines.is_empty() {
        return None;
    }
    let first = search_lines[0];

    let exact_first_matches: Vec<usize> = orig_lines
        .iter()
        .enumerate()
        .filter(|(_, line)| line.trim() == first)
        .map(|(idx, _)| idx)
        .collect();

    let best_idx = if !exact_first_matches.is_empty() {
        exact_first_matches.into_iter().max_by_key(|&idx| {
            let window_end = (idx + search_lines.len() + 2).min(orig_lines.len());
            let matched = search_lines
                .iter()
                .filter(|&&s| orig_lines[idx..window_end].iter().any(|ol| ol.trim() == s))
                .count();
            (matched, std::cmp::Reverse(idx))
        })
    } else {
        let tokenize = |s: &str| -> Vec<String> {
            s.split(|c: char| !c.is_alphanumeric() && c != '_')
                .filter(|t| t.len() >= 2)
                .map(|t| t.to_lowercase())
                .collect()
        };
        let search_tokens: Vec<(&str, Vec<String>)> =
            search_lines.iter().map(|&s| (s, tokenize(s))).collect();

        let mut best: Option<(usize, usize)> = None;
        for (idx, &orig_line) in orig_lines.iter().enumerate() {
            let trimmed_orig = orig_line.trim();
            if trimmed_orig.is_empty() {
                continue;
            }
            let orig_tokens = tokenize(trimmed_orig);
            let mut line_best_score = 0usize;
            for (s_idx, (s_line, s_toks)) in search_tokens.iter().enumerate() {
                let score = if trimmed_orig == *s_line {
                    200 + s_line.len()
                } else if trimmed_orig.len() >= 4
                    && s_line.len() >= 4
                    && (trimmed_orig.contains(*s_line) || s_line.contains(trimmed_orig))
                {
                    100 + trimmed_orig.len().min(s_line.len())
                } else if !s_toks.is_empty() && !orig_tokens.is_empty() {
                    let hits: Vec<&String> = s_toks.iter().filter(|t| orig_tokens.contains(t)).collect();
                    if hits.is_empty() {
                        0
                    } else {
                        hits.len() * 10
                            + hits.iter().map(|t| t.len()).sum::<usize>()
                            + if s_idx == 0 { 5 } else { 0 }
                    }
                } else {
                    0
                };
                line_best_score = line_best_score.max(score);
            }
            if line_best_score > 0 && best.map(|(_, s)| line_best_score > s).unwrap_or(true) {
                best = Some((idx, line_best_score));
            }
        }
        best.map(|(idx, _)| idx)
    };

    let idx = best_idx?;
    let window = 14usize;
    let mut start = idx.saturating_sub(5);
    let end = (start + window).min(orig_lines.len());
    if end == orig_lines.len() {
        start = end.saturating_sub(window);
    }
    Some(
        orig_lines[start..end]
            .iter()
            .enumerate()
            .map(|(offset, line)| format!("{:>4} | {}", start + offset + 1, line))
            .collect::<Vec<_>>()
            .join("\n"),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn test_config() -> HarnessConfig {
        serde_yaml::from_str("agents:\n  ti_manager:\n    model: m\n").unwrap()
    }

    fn tmp(tag: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!(
            "oai_tools_{}_{}_{}",
            tag,
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default()
                .as_nanos()
        ));
        fs::create_dir_all(&d).unwrap();
        d
    }

    fn all() -> Vec<String> {
        ALL_TOOLS.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn glob_and_find_files_filter_cleanly() {
        assert!(glob_matches("*.rs", "src/core/client.rs"));
        assert!(!glob_matches("*.toml", "src/core/client.rs"));
        assert!(glob_matches("src/*.rs", "src/main.rs"));
        assert!(!glob_matches("src/*.rs", "src/core/main.rs"));
        assert!(glob_matches("src/**/*.rs", "src/core/main.rs"));
        assert!(glob_matches("relay", "cowork_mobile/relay/Cargo.toml"));
    }

    #[tokio::test]
    async fn numbers_and_flags_sent_as_text_are_obeyed() {
        let ws = tmp("tipos");
        let cfg = test_config();
        let allowed = all();
        let ctx = ToolCtx { workspace: &ws, config: &cfg, agent: "semi_sr_dev", allowed: &allowed };
        fs::write(ws.join("a.txt"), (1..=150).map(|i| format!("fila {}\n", i)).collect::<String>()).unwrap();
        let out = execute_tool(&ctx, "read_file", r#"{"path":"a.txt","start_line":"120","end_line":"121"}"#).await.text;
        assert!(out.contains("fila 120") && out.contains("fila 121") && !out.contains("fila 1\n") && !out.contains("fila 122"), "{}", out);
        let out = execute_tool(&ctx, "search_code", r#"{"query":"fila 14[89]$","regex":"true"}"#).await.text;
        assert_eq!(out.lines().count(), 2, "{}", out);
        let out = execute_tool(&ctx, "read_file", r#"{"path":"a.txt","start_line":"la 120"}"#).await;
        assert!(!out.ok && out.text.contains("start_line"), "{}", out.text);
        let _ = fs::remove_dir_all(&ws);
    }

    #[tokio::test]
    async fn an_incomplete_search_says_so() {
        let ws = tmp("busqueda");
        let cfg = test_config();
        let allowed = all();
        let ctx = ToolCtx { workspace: &ws, config: &cfg, agent: "explorer", allowed: &allowed };
        fs::write(ws.join("justo.txt"), "aguja\n".repeat(50)).unwrap();
        let out = execute_tool(&ctx, "search_code", r#"{"query":"aguja"}"#).await.text;
        assert!(out.lines().count() == 51 && out.contains("[TOTAL EXACTO: 50 líneas coinciden, en 1 archivo(s)]") && !out.contains("INCOMPLETA"), "{}", out);
        fs::write(ws.join("otro.txt"), "aguja\n").unwrap();
        let out = execute_tool(&ctx, "search_code", r#"{"query":"aguja"}"#).await.text;
        assert!(out.lines().count() == 52 && out.contains("LISTA INCOMPLETA"), "{}", out);
        assert!(out.contains("[TOTAL EXACTO: 51 líneas coinciden, en 2 archivo(s)]"), "{}", out);
        fs::write(ws.join("enorme.log"), "x".repeat(1_600_000)).unwrap();
        let out = execute_tool(&ctx, "search_code", r#"{"query":"nada_de_esto"}"#).await.text;
        assert!(out.contains("Sin coincidencias") && out.contains("enorme.log"), "{}", out);
        let _ = fs::remove_dir_all(&ws);
    }

    #[tokio::test]
    async fn disallowed_tools_are_rejected_even_if_model_calls_them() {
        let ws = tmp("allow");
        let cfg = test_config();
        let allowed = vec!["read_file".to_string()];
        let ctx = ToolCtx { workspace: &ws, config: &cfg, agent: "explorer", allowed: &allowed };
        let out = execute_tool(&ctx, "shell_exec", r#"{"command":"echo pwned > x.txt"}"#).await;
        assert!(!out.ok);
        assert!(out.text.contains("no está permitida"));
        assert!(!ws.join("x.txt").exists());
        let _ = fs::remove_dir_all(&ws);
    }

    #[tokio::test]
    async fn write_outside_workspace_and_missing_content_are_rejected() {
        let ws = tmp("write");
        let cfg = test_config();
        let allowed = all();
        let ctx = ToolCtx { workspace: &ws, config: &cfg, agent: "dev", allowed: &allowed };
        let out = execute_tool(&ctx, "write_file", r#"{"path":"../evil.txt","content":"x"}"#).await;
        assert!(!out.ok, "{}", out.text);
        fs::write(ws.join("keep.txt"), "importante").unwrap();
        let out = execute_tool(&ctx, "write_file", r#"{"path":"keep.txt"}"#).await;
        assert!(!out.ok);
        assert_eq!(fs::read_to_string(ws.join("keep.txt")).unwrap(), "importante");
        let out = execute_tool(&ctx, "write_file", r#"{"path":"src/new.rs","content":"fn main() {}\n"}"#).await;
        assert!(out.ok && out.mutated, "{}", out.text);
        let _ = fs::remove_dir_all(&ws);
    }

    #[tokio::test]
    async fn read_file_handles_inverted_ranges_without_panicking() {
        let ws = tmp("read");
        fs::write(ws.join("a.txt"), "1\n2\n3\n").unwrap();
        let cfg = test_config();
        let allowed = all();
        let ctx = ToolCtx { workspace: &ws, config: &cfg, agent: "dev", allowed: &allowed };
        let out = execute_tool(&ctx, "read_file", r#"{"path":"a.txt","start_line":300,"end_line":100}"#).await;
        assert!(out.ok, "{}", out.text);
        assert!(out.text.contains("   3 | 3"));
        let _ = fs::remove_dir_all(&ws);
    }

    #[tokio::test]
    async fn vision_inspect_confines_model_chosen_paths() {
        let ws = tmp("vision");
        let cfg = test_config();
        let allowed = all();
        let ctx = ToolCtx { workspace: &ws, config: &cfg, agent: "dev", allowed: &allowed };
        for target in ["file:///etc/passwd", "../fuera.png"] {
            let args = json!({ "target": target }).to_string();
            let out = execute_tool(&ctx, "vision_inspect", &args).await;
            assert!(!out.ok, "{} → {}", target, out.text);
        }
        let _ = fs::remove_dir_all(&ws);
    }

    #[tokio::test]
    async fn documents_are_read_and_searched_but_never_overwritten_with_text() {
        let ws = tmp("documentos");
        let cfg = test_config();
        let bytes = documents::tests::docx("<w:p><w:r><w:t>El proveedor es Riegos del Valle</w:t></w:r></w:p>");
        fs::write(ws.join("contrato.docx"), &bytes).unwrap();
        fs::write(ws.join("roto.pdf"), "%PDF-1.4 basura").unwrap();
        fs::write(ws.join("nota.txt"), "sin relación").unwrap();
        let allowed = all();
        let ctx = ToolCtx { workspace: &ws, config: &cfg, agent: "a", allowed: &allowed };
        let out = execute_tool(&ctx, "read_file", r#"{"path":"contrato.docx"}"#).await;
        assert!(out.ok && out.text.contains("[Word") && out.text.contains("   1 | El proveedor es Riegos"), "{}", out.text);
        let out = execute_tool(&ctx, "search_code", r#"{"query":"proveedor"}"#).await.text;
        assert!(out.contains("contrato.docx:1: El proveedor") && out.contains("No se buscó en 1 documento(s)") && out.contains("roto.pdf"), "{}", out);
        // Un documento ilegible puede contenerlo: no se afirma que falte
        assert!(!absent_from_project(&ws, "Aspersor"));
        for (tool, args) in [
            ("write_file", r#"{"path":"contrato.docx","content":"texto"}"#),
            ("append_file", r#"{"path":"contrato.docx","content":"texto"}"#),
            ("apply_diff", r#"{"path":"contrato.docx","search":"Valle","replace":"Monte"}"#),
            ("write_file", r#"{"path":"nuevo.xlsx","content":"a,b"}"#),
            ("copy_code", r#"{"path":"nuevo.pdf","from":["nota.txt"]}"#),
        ] {
            let out = execute_tool(&ctx, tool, args).await;
            assert!(!out.ok && out.text.contains("[ERROR FORMATO]"), "{}: {}", tool, out.text);
        }
        assert_eq!(fs::read(ws.join("contrato.docx")).unwrap(), bytes);
        assert!(!ws.join("nuevo.xlsx").exists() && !ws.join("nuevo.pdf").exists());
        let _ = fs::remove_dir_all(&ws);
    }

    #[tokio::test]
    async fn apply_diff_errors_are_actionable_and_hunks_independent() {
        let ws = tmp("diff");
        let cfg = test_config();
        let allowed = all();
        let ctx = ToolCtx { workspace: &ws, config: &cfg, agent: "dev", allowed: &allowed };
        fs::write(
            ws.join("service.rs"),
            "use old_crate::A;\n\nfn one() -> i32 {\n    1\n}\n\nfn two() -> i32 {\n    2\n}\n",
        )
        .unwrap();
        let r1 = execute_tool(&ctx, "apply_diff", r#"{"path":"service.rs","search":"use old_crate::A;","replace":"use new_crate::A;"}"#).await;
        assert!(r1.ok, "{}", r1.text);
        let r2 = execute_tool(&ctx, "apply_diff", r#"{"path":"service.rs","search":"fn one() -> i32 {\n    999\n}","replace":"x"}"#).await;
        assert!(!r2.ok && r2.text.contains("Fragmento más cercano"), "{}", r2.text);
        let r3 = execute_tool(&ctx, "apply_diff", r#"{"path":"service.rs","search":"","replace":"x"}"#).await;
        assert!(!r3.ok && r3.text.contains("vacío"));
        let r4 = execute_tool(&ctx, "apply_diff", r#"{"path":"service.rs","search":"-> i32 {","replace":"-> i64 {"}"#).await;
        assert!(!r4.ok && r4.text.contains("2 veces"), "{}", r4.text);
        let final_content = fs::read_to_string(ws.join("service.rs")).unwrap();
        assert!(final_content.starts_with("use new_crate::A;"));
        assert!(!final_content.starts_with("x"));
        let _ = fs::remove_dir_all(&ws);
    }

    #[tokio::test]
    async fn search_code_respects_gitignore_and_regex() {
        let ws = tmp("search");
        fs::create_dir_all(ws.join("src")).unwrap();
        fs::create_dir_all(ws.join("gen")).unwrap();
        fs::write(ws.join(".gitignore"), "gen/\n").unwrap();
        fs::write(ws.join("src/lib.rs"), "fn alpha() {}\nfn Beta() {}\n").unwrap();
        fs::write(ws.join("gen/out.rs"), "fn alpha() {}\n").unwrap();
        let cfg = test_config();
        let allowed = all();
        let ctx = ToolCtx { workspace: &ws, config: &cfg, agent: "dev", allowed: &allowed };
        let out = execute_tool(&ctx, "search_code", r#"{"query":"alpha"}"#).await;
        assert!(out.text.contains("src/lib.rs:1"), "{}", out.text);
        assert!(!out.text.contains("gen/out.rs"), "{}", out.text);
        let out = execute_tool(&ctx, "search_code", r#"{"query":"fn (alpha|beta)","regex":true}"#).await;
        assert!(out.text.contains("src/lib.rs:2"), "{}", out.text);
        // Un patrón sin `regex`: decir que no hay nada sería falso
        let out = execute_tool(&ctx, "search_code", r#"{"query":"^fn .*eta"}"#).await;
        assert!(out.text.contains("src/lib.rs:2") && out.text.contains("Interpretado como expresión regular"), "{}", out.text);
        let out = execute_tool(&ctx, "search_code", r#"{"query":"^nada.*"}"#).await;
        assert!(out.text.starts_with("Sin coincidencias para '^nada.*'"), "{}", out.text);
        let _ = fs::remove_dir_all(&ws);
    }

    /// Con FrogMini: `echo … > nota.md` dejó un UTF-16 que luego no se podía leer ni ampliar.
    #[tokio::test]
    async fn files_in_windows_encodings_can_be_read_searched_and_extended() {
        let ws = tmp("enc");
        let cfg = test_config();
        let allowed = all();
        let ctx = ToolCtx { workspace: &ws, config: &cfg, agent: "m", allowed: &allowed };
        let utf16: Vec<u8> = "\u{feff}Año: 793,25 €\r\n".encode_utf16().flat_map(u16::to_le_bytes).collect();
        for (name, bytes) in [("a.md", utf16), ("b.md", b"A\xf1o: 793,25 \x80\r\n".to_vec())] {
            fs::write(ws.join(name), bytes).unwrap();
            let call = |extra: serde_json::Value| {
                let mut a = json!({ "path": name });
                a.as_object_mut().unwrap().extend(extra.as_object().unwrap().clone());
                a.to_string()
            };
            let read = execute_tool(&ctx, "read_file", &call(json!({}))).await.text;
            assert!(read.contains("Año: 793,25 €"), "{}", read);
            let added = execute_tool(&ctx, "append_file", &call(json!({ "content": "Señal" }))).await.text;
            assert!(added.contains("tiene 2 líneas") && !added.contains("UTF-8"), "{}", added);
            assert!(execute_tool(&ctx, "apply_diff", &call(json!({ "search": "Señal", "replace": "Señal → fin" }))).await.text.contains("UTF-8") == (name == "b.md"));
            assert_eq!(fsutil::read_text(&ws.join(name)).unwrap().content.trim_end(), "Año: 793,25 €\nSeñal → fin");
        }
        let found = execute_tool(&ctx, "search_code", r#"{"query":"Año"}"#).await.text;
        assert!(found.contains("a.md") && found.contains("b.md"), "{}", found);
        let _ = fs::remove_dir_all(&ws);
    }

    #[tokio::test]
    async fn project_memory_read_append_roundtrip() {
        let ws = tmp("mem");
        let cfg = test_config();
        let allowed = all();
        let ctx = ToolCtx { workspace: &ws, config: &cfg, agent: "m", allowed: &allowed };
        assert!(execute_tool(&ctx, "project_memory", r#"{"action":"read"}"#).await.text.contains("Sin memoria"));
        assert!(execute_tool(&ctx, "project_memory", r#"{"action":"append","content":"Puerto API 8090"}"#).await.ok);
        assert!(execute_tool(&ctx, "project_memory", r#"{"action":"read"}"#).await.text.contains("Puerto API 8090"));
        let _ = fs::remove_dir_all(&ws);
    }
}
