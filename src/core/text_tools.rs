//! Herramientas explicadas como texto, para modelos cuya plantilla no las menciona (DeepSeek-R1 Distill,
//! DeepCoder…). El servidor las descarta sin avisar y el modelo responde que no puede abrir archivos.

use crate::core::client::{ChatMessage, ToolCall};
use crate::core::loop_guard::parse_json_tool_block;
use serde_json::{json, Value};

/// Nombre que solo puede aparecer en el prompt si la plantilla incluye las herramientas.
pub const PROBE: &str = "oai_sonda_de_herramientas";

/// Petición a `/apply-template` de llama-server: con ella se ve el prompt que recibiría el modelo.
pub fn probe_request(model: &str) -> Value {
    json!({
        "model": model,
        "messages": [{ "role": "system", "content": "s" }, { "role": "user", "content": "u" }],
        "tools": [{ "type": "function", "function": {
            "name": PROBE, "description": "d", "parameters": { "type": "object", "properties": {} }
        }}],
    })
}

/// El historial con las herramientas, las llamadas y los resultados escritos como texto corriente.
pub fn as_text(messages: Vec<ChatMessage>, tools: &[Value]) -> Vec<ChatMessage> {
    let list: Vec<String> = tools.iter().map(|t| t.get("function").unwrap_or(t).to_string()).collect();
    let guide = format!(
        "\n\n# Herramientas\nTrabajas con estas funciones, una por línea:\n{}\n\n\
         Para usar una, termina tu respuesta con un único bloque como este y no escribas nada después:\n\
         ```json\n{{\"name\": \"nombre\", \"arguments\": {{\"parametro\": \"valor\"}}}}\n```\n\
         Pide UNA cada vez y espera: su resultado te llegará en el siguiente mensaje. No supongas lo que devolverá. \
         Cuando la tarea esté terminada, responde en texto normal, sin ningún bloque.",
        list.join("\n")
    );
    let mut out: Vec<ChatMessage> = messages
        .into_iter()
        .map(|mut m| {
            if let Some(calls) = m.tool_calls.take() {
                let mut text = m.content.take().unwrap_or_default();
                for c in calls {
                    let args: Value = serde_json::from_str(&c.function.arguments).unwrap_or(Value::String(c.function.arguments));
                    text.push_str(&format!("\n```json\n{}\n```", json!({ "name": c.function.name, "arguments": args })));
                }
                m.content = Some(text.trim_start().to_string());
            }
            if m.role == "tool" {
                let name = m.name.take().unwrap_or_default();
                return ChatMessage::user(format!("[RESULTADO de `{}`]\n{}", name, m.content.unwrap_or_default()));
            }
            m
        })
        .collect();
    match out.first_mut().filter(|m| m.role == "system") {
        Some(m) => m.content.get_or_insert_with(String::new).push_str(&guide),
        None => out.insert(0, ChatMessage::system(guide.trim_start())),
    }
    out
}

/// Primera llamada escrita en la respuesta y el texto que la precede. Lo que sigue se descarta: el modelo
/// lo escribió sin haber visto el resultado.
pub fn first_call(content: &str, tools: &[Value]) -> Option<(String, ToolCall)> {
    let known = |name: &str| tools.iter().any(|t| t["function"]["name"] == name);
    for (start, _) in content.match_indices('{') {
        let Some(len) = object_len(&content[start..]) else { continue };
        let Some(call) = parse_json_tool_block(&content[start..start + len]).filter(|c| known(&c.function.name)) else { continue };
        let before = content[..start].trim_end();
        let before = before.strip_suffix("```json").or_else(|| before.strip_suffix("```")).unwrap_or(before);
        return Some((before.trim().to_string(), call));
    }
    None
}

/// Longitud del objeto JSON que empieza en `text`, sin contar las llaves que van dentro de cadenas.
fn object_len(text: &str) -> Option<usize> {
    let (mut depth, mut in_string, mut escaped) = (0usize, false, false);
    for (i, c) in text.char_indices() {
        match c {
            _ if escaped => escaped = false,
            '\\' if in_string => escaped = true,
            '"' => in_string = !in_string,
            '{' if !in_string => depth += 1,
            '}' if !in_string => {
                depth -= 1;
                if depth == 0 {
                    return Some(i + 1);
                }
            }
            _ => {}
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tools() -> Vec<Value> {
        ["read_file", "write_file"].iter().map(|n| json!({ "type": "function", "function": { "name": n } })).collect()
    }

    #[test]
    fn the_first_call_is_taken_and_guesses_after_it_are_dropped() {
        // Respuesta real de DeepCoder 14B: pide leer y, sin esperar, inventa lo que escribiría
        let answer = "Primero leo el archivo.\n\n{\"name\": \"read_file\", \"arguments\": {\"path\": \"a.js\"}}\n\nSupongamos que falla.\n\n{\"name\": \"write_file\", \"arguments\": {\"path\": \"a.js\", \"content\": \"x\"}}";
        let (text, call) = first_call(answer, &tools()).unwrap();
        assert_eq!((text.as_str(), call.function.name.as_str()), ("Primero leo el archivo.", "read_file"));

        let fenced = "```json\n{\"name\": \"write_file\", \"arguments\": {\"path\": \"b.js\", \"content\": \"if (a) { b('}') }\"}}\n```";
        let (text, call) = first_call(fenced, &tools()).unwrap();
        assert!(text.is_empty() && call.function.arguments.contains("b('}')"));

        for no in ["La función usa { a: 1 } y ya está.", "{\"name\": \"borrar_todo\", \"arguments\": {}}", "{\"name\": \"read_file\", \"arguments\": {\"path\": "] {
            assert!(first_call(no, &tools()).is_none(), "{no}");
        }
    }

    #[test]
    fn calls_and_results_travel_as_plain_text() {
        let (_, call) = first_call("{\"name\": \"read_file\", \"arguments\": {\"path\": \"a.js\"}}", &tools()).unwrap();
        let mut turn = ChatMessage::assistant("");
        (turn.content, turn.tool_calls) = (None, Some(vec![call.clone()]));
        let sent = as_text(vec![ChatMessage::system("s"), ChatMessage::user("u"), turn, ChatMessage::tool_result(&call.id, "read_file", "contenido")], &tools());
        assert!(sent.iter().all(|m| m.role != "tool" && m.tool_calls.is_none()));
        assert!(sent[0].content.as_ref().unwrap().contains("\"write_file\""));
        assert_eq!(first_call(sent[2].content.as_ref().unwrap(), &tools()).unwrap().1.function.arguments, call.function.arguments);
        assert_eq!(sent[3].content.as_deref(), Some("[RESULTADO de `read_file`]\ncontenido"));
    }
}
