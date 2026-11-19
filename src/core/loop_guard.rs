use crate::core::client::{next_call_id, FunctionCall, ToolCall};
use regex::Regex;
use serde_json::{Map, Value};
use std::collections::VecDeque;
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
    R.get_or_init(|| Regex::new(r"(?s)<function=([A-Za-z0-9_\-]+)>(.*?)</function>").unwrap())
}
fn re_xml_param() -> &'static Regex {
    static R: OnceLock<Regex> = OnceLock::new();
    R.get_or_init(|| Regex::new(r"(?s)<parameter=([A-Za-z0-9_\-]+)>\n?(.*?)\n?</parameter>").unwrap())
}

/// Parser tolerante para modelos locales que no emiten `tool_calls` nativos.
/// Reconoce, en orden: `<tool_call>{json}</tool_call>` (Hermes/Qwen), `<function=x><parameter=y>`
/// (Qwen3-Coder XML) y, solo si el nombre está en `allowed`, bloques ```json {"name":…}```.
/// Esto último evita ejecutar por accidente un ejemplo JSON incluido en una respuesta final.
pub fn extract_tolerant_tool_calls(
    content: &str,
    existing: &[ToolCall],
    allowed: &[String],
) -> Vec<ToolCall> {
    if !existing.is_empty() {
        return existing.to_vec();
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
        for p in re_xml_param().captures_iter(&cap[2]) {
            let raw = p[2].to_string();
            let val = serde_json::from_str::<Value>(&raw)
                .ok()
                .filter(|v| v.is_number() || v.is_boolean() || v.is_array() || v.is_object())
                .unwrap_or(Value::String(raw));
            args.insert(p[1].to_string(), val);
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

    re_code_fence()
        .captures_iter(content)
        .filter_map(|cap| parse_json_tool_block(&cap[1]))
        .filter(|tc| allowed.iter().any(|a| a == &tc.function.name))
        .collect()
}

fn parse_json_tool_block(raw_json: &str) -> Option<ToolCall> {
    let val: Value = serde_json::from_str(raw_json.trim()).ok()?;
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
        s.to_string()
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

const WINDOW: usize = 8;

/// Detector de bucles (Loop & Entropy Guard).
/// - Bloquea la (`max_repeats`+1)-ésima llamada idéntica dentro de las últimas 8 llamadas
///   (cubre repeticiones consecutivas y bucles alternados A-B-A-B).
/// - Una mutación exitosa (`apply_diff`, `write_file`, `shell_exec`…) limpia la ventana:
///   releer un archivo después de editarlo es legítimo.
pub struct LoopGuard {
    recent: VecDeque<String>,
    max_repeats: usize,
}

impl LoopGuard {
    pub fn new(max_repeats: usize) -> Self {
        Self {
            recent: VecDeque::with_capacity(WINDOW),
            max_repeats: max_repeats.max(1),
        }
    }

    /// Registra una llamada y devuelve `Err(mensaje_correctivo)` si detecta un bucle.
    pub fn check_call(&mut self, tool_name: &str, arguments: &str) -> Result<(), String> {
        let sig = signature(tool_name, arguments);
        let in_window = self.recent.iter().filter(|s| **s == sig).count();

        if in_window >= self.max_repeats {
            return Err(format!(
                "[LOOP GUARD BLOQUEADO]: Ya invocaste `{}` con exactamente los mismos argumentos {} veces recientes. \
                 Cambia de enfoque, verifica los parámetros o concluye tu reporte.",
                tool_name,
                in_window + 1
            ));
        }
        if self.recent.len() == WINDOW {
            self.recent.pop_front();
        }
        self.recent.push_back(sig);
        Ok(())
    }

    /// El estado del workspace cambió: las lecturas previas ya no son redundantes.
    pub fn note_mutation(&mut self) {
        self.recent.clear();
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
}
