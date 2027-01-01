//! Herramientas explicadas como texto, para modelos cuya plantilla no las menciona (DeepSeek-R1 Distill,
//! DeepCoder…) o usa un formato que el servidor no sabe leer (FrogMini). En el primer caso el servidor las
//! descarta sin avisar y el modelo dice que no puede abrir archivos; en el segundo rechaza cada llamada.

use crate::core::client::{ChatMessage, ToolCall};
use crate::core::loop_guard::{extract_tolerant_tool_calls, parse_json_tool_block};
use regex::Regex;
use serde_json::{json, Value};
use std::sync::LazyLock;

/// Nombre que solo puede aparecer en el prompt si la plantilla incluye las herramientas.
pub const PROBE: &str = "oai_sonda_de_herramientas";

/// Formato en que se le piden las llamadas.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Style {
    Json,
    /// `<function=x><parameter=y>valor</parameter></function>`: el código viaja sin escapar.
    Xml,
}

/// Qué hacer con el prompt que devuelve la sonda; `None`: el servidor se encarga de las herramientas.
pub fn style_for(prompt: &str) -> Option<Style> {
    if prompt.is_empty() {
        None
    } else if !prompt.contains(PROBE) {
        Some(Style::Json)
    } else {
        // Sin una etiqueta que envuelva la llamada, llama-server (b12791 y b13662) no sabe dónde acaba cada
        // parámetro: contesta 500 «does not match the expected peg-native format» o los junta todos en uno
        (prompt.contains("<function=") && !prompt.contains("tool_call")).then_some(Style::Xml)
    }
}

fn call_text(name: &str, args: &Value, style: Style) -> String {
    if style == Style::Json {
        return format!("\n```json\n{}\n```", json!({ "name": name, "arguments": args }));
    }
    let params: String = args
        .as_object()
        .into_iter()
        .flatten()
        .map(|(k, v)| format!("<parameter={}>{}</parameter>\n", k, v.as_str().map_or_else(|| v.to_string(), str::to_string)))
        .collect();
    format!("\n<function={}>\n{}</function>", name, params)
}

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
pub fn as_text(messages: Vec<ChatMessage>, tools: &[Value], style: Style) -> Vec<ChatMessage> {
    let list: Vec<String> = tools.iter().map(|t| t.get("function").unwrap_or(t).to_string()).collect();
    let (example, block) = match style {
        Style::Json => ("```json\n{\"name\": \"nombre\", \"arguments\": {\"parametro\": \"valor\"}}\n```", "un único bloque como este"),
        Style::Xml => (
            "<function=nombre>\n<parameter=parametro_1>valor</parameter>\n<parameter=parametro_2>valor</parameter>\n</function>",
            "una única llamada con esta forma (los valores se escriben tal cual, sin escapar nada)",
        ),
    };
    let guide = format!(
        "\n\n# Herramientas\nTrabajas con estas funciones, una por línea:\n{}\n\n\
         Para usar una, termina tu respuesta con {} y no escribas nada después:\n\
         {}\n\
         Pide UNA cada vez y espera: su resultado te llegará en el siguiente mensaje. No supongas lo que devolverá. \
         Cuando la tarea esté terminada, responde en texto normal, sin ninguna llamada.",
        list.join("\n"),
        block,
        example
    );
    let mut out: Vec<ChatMessage> = messages
        .into_iter()
        .map(|mut m| {
            if let Some(calls) = m.tool_calls.take() {
                let mut text = m.content.take().unwrap_or_default();
                for c in calls {
                    let args: Value = serde_json::from_str(&c.function.arguments).unwrap_or(Value::String(c.function.arguments));
                    text.push_str(&call_text(&c.function.name, &args, style));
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

/// Historial para pedir solo texto: sin herramientas declaradas, muchas plantillas y servidores no admiten
/// llamadas ni resultados en los mensajes.
pub fn without_calls(messages: Vec<ChatMessage>) -> Vec<ChatMessage> {
    messages
        .into_iter()
        .filter_map(|mut m| {
            m.tool_calls = None;
            if m.role == "tool" {
                let name = m.name.take().unwrap_or_default();
                return Some(ChatMessage::user(format!("[RESULTADO de `{}`]\n{}", name, m.content.unwrap_or_default())));
            }
            (m.role != "assistant" || m.content.as_deref().is_some_and(|c| !c.trim().is_empty())).then_some(m)
        })
        .collect()
}

/// Etiquetas de apertura mal escritas pero inequívocas, vistas en FrogMini: `<function>leer</function>` y
/// `<function=leer</function>`. Solo con el nombre de una herramienta que existe y al principio de una línea.
fn fix_open_tag(content: &str, known: impl Fn(&str) -> bool) -> String {
    static R: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(?m)^([ \t]*)<function(?:=|>)[ \t]*([A-Za-z0-9_\-]+)[ \t]*</function>").unwrap());
    R.replace(content, |c: &regex::Captures| if known(&c[2]) { format!("{}<function={}>", &c[1], &c[2]) } else { c[0].to_string() }).into_owned()
}

/// Primera llamada escrita en la respuesta y el texto que la precede. Lo que sigue se descarta: el modelo
/// lo escribió sin haber visto el resultado.
pub fn first_call(content: &str, tools: &[Value]) -> Option<(String, ToolCall)> {
    let known = |name: &str| tools.iter().any(|t| t["function"]["name"] == name);
    let content = &fix_open_tag(content, known);
    if let Some((before, rest)) = content.split_once("<function=") {
        let one = rest.find("</function>").map_or(rest.len(), |end| end + "</function>".len());
        let call = extract_tolerant_tool_calls(&format!("<function={}", &rest[..one]), &[], &[]).into_iter().next();
        if let Some(call) = call.filter(|c| known(&c.function.name)) {
            return Some((before.trim().to_string(), call));
        }
    }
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
    fn each_template_gets_the_format_it_can_use() {
        let frog = format!("<tools>\n{PROBE}\n</tools>\nuse this XML format:\n<function=function_name>\n  <parameter=param1>value1</parameter>\n</function>");
        assert_eq!(style_for(&frog), Some(Style::Xml));
        assert_eq!(style_for(&format!("{PROBE}\n<tool_call>\n<function=x>\n</function>\n</tool_call>")), None, "Qwen3-Coder: el servidor lo entiende");
        assert_eq!(style_for(&format!("{PROBE}\n<tool_call>\n{{}}</tool_call>")), None);
        assert_eq!(style_for("solo la pregunta"), Some(Style::Json));
        assert_eq!(style_for(""), None);
    }

    #[test]
    fn xml_calls_keep_code_as_written() {
        let answer = "Creo el archivo.\n\n<function=write_file>\n  <parameter=path>a.html</parameter>\n  <parameter=content>\n<p class=\"a\">{\"x\": '\\n'}</p>\n</parameter>\n</function>\n<function=read_file>\n<parameter=path>b.js</parameter>\n</function>";
        let (text, call) = first_call(answer, &tools()).unwrap();
        assert_eq!((text.as_str(), call.function.name.as_str()), ("Creo el archivo.", "write_file"));
        let args: Value = serde_json::from_str(&call.function.arguments).unwrap();
        assert_eq!(args["content"], "<p class=\"a\">{\"x\": '\\n'}</p>");
        // Lo que se le devuelve en el historial tiene la misma forma que lo que se le pide
        let mut turn = ChatMessage::assistant("");
        (turn.content, turn.tool_calls) = (None, Some(vec![call.clone()]));
        let sent = as_text(vec![ChatMessage::system("s"), ChatMessage::user("u"), turn], &tools(), Style::Xml);
        assert!(sent[0].content.as_ref().unwrap().contains("<parameter=parametro_1>") && !sent[0].content.as_ref().unwrap().contains("```json"));
        assert_eq!(first_call(sent[2].content.as_ref().unwrap(), &tools()).unwrap().1.function.arguments, call.function.arguments);
        assert!(first_call("<function=borrar_todo>\n</function>", &tools()).is_none());
        for broken in ["<function=read_file</function>\n<parameter=path>b.js</parameter>\n</function>", "<function>read_file</function>\n<parameter=path>b.js</parameter>\n</function>"] {
            assert_eq!(first_call(broken, &tools()).unwrap().1.function.arguments, r#"{"path":"b.js"}"#, "{broken}");
        }
        assert_eq!(first_call("<function>read_file</function>\n</function>", &tools()).unwrap().1.function.arguments, "{}");
        assert!(first_call("La etiqueta <function>read_file</function> no va aquí", &tools()).is_none());
        assert!(first_call("<function=write_file>\n<parameter=path>a.js", &tools()).is_none(), "una llamada cortada no se ejecuta");
    }

    #[test]
    fn calls_and_results_travel_as_plain_text() {
        let (_, call) = first_call("{\"name\": \"read_file\", \"arguments\": {\"path\": \"a.js\"}}", &tools()).unwrap();
        let mut turn = ChatMessage::assistant("");
        (turn.content, turn.tool_calls) = (None, Some(vec![call.clone()]));
        let sent = as_text(vec![ChatMessage::system("s"), ChatMessage::user("u"), turn, ChatMessage::tool_result(&call.id, "read_file", "contenido")], &tools(), Style::Json);
        assert!(sent.iter().all(|m| m.role != "tool" && m.tool_calls.is_none()));
        assert!(sent[0].content.as_ref().unwrap().contains("\"write_file\""));
        assert_eq!(first_call(sent[2].content.as_ref().unwrap(), &tools()).unwrap().1.function.arguments, call.function.arguments);
        assert_eq!(sent[3].content.as_deref(), Some("[RESULTADO de `read_file`]\ncontenido"));
    }
}
