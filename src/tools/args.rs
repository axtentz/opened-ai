//! Ajusta los argumentos de una llamada a los tipos del esquema. Los modelos locales mandan `"120"` o
//! `"true"` como texto: ignorarlo en silencio les hace trabajar con datos que no pidieron.

use super::get_tools_schema;
use serde_json::{Map, Value};

fn builtin_properties(tool: &str) -> Option<Map<String, Value>> {
    get_tools_schema(&[tool.to_string()]).first().and_then(properties)
}

fn properties(schema: &Value) -> Option<Map<String, Value>> {
    schema["function"]["parameters"]["properties"].as_object().cloned()
}

/// `true` si el parámetro es de texto: su valor se respeta aunque parezca JSON (p. ej. un `package.json`).
pub fn is_text_param(tool: &str, param: &str) -> bool {
    builtin_properties(tool).is_some_and(|p| p.get(param).is_some_and(|s| s["type"] == "string"))
}

/// Devuelve los argumentos con los tipos del esquema, o un error que dice qué parámetro corregir.
/// `mcp` son los esquemas de herramientas externas.
pub fn normalize(tool: &str, raw: &str, mcp: &[Value]) -> Result<String, String> {
    let external = mcp.iter().find(|s| s["function"]["name"] == tool);
    let props = match external {
        Some(s) => properties(s),
        None => builtin_properties(tool),
    };
    let (Some(props), Ok(Value::Object(mut args))) = (props, serde_json::from_str::<Value>(raw)) else {
        return Ok(raw.to_string());
    };
    let mut changed = false;
    for (name, spec) in &props {
        let Some(kind) = spec["type"].as_str() else { continue };
        let Some(value) = args.get(name) else { continue };
        match fit(kind, value, external.is_some()) {
            Fit::Same => {}
            Fit::Change(v) => {
                args.insert(name.clone(), v);
                changed = true;
            }
            Fit::Absent => {
                args.remove(name);
                changed = true;
            }
            Fit::Wrong(expected) => {
                let shown: String = value.to_string().chars().take(80).collect();
                return Err(format!(
                    "[ERROR ARGUMENTOS]: `{}` de `{}` debe ser {} y llegó {}. No se ejecutó nada: corrige ese valor y repite la llamada.",
                    name, tool, expected, shown
                ));
            }
        }
    }
    Ok(if changed { Value::Object(args).to_string() } else { raw.to_string() })
}

enum Fit {
    Same,
    Change(Value),
    /// Vacío donde se esperaba un número o un sí/no: equivale a no haberlo enviado.
    Absent,
    Wrong(&'static str),
}

fn fit(kind: &str, value: &Value, external: bool) -> Fit {
    let text = value.as_str().map(str::trim);
    if value.is_null() || (text == Some("") && kind != "string") {
        // Una herramienta externa puede distinguir `null` de ausente
        return if external { Fit::Same } else { Fit::Absent };
    }
    match kind {
        "integer" => {
            let n = match (value.as_i64(), value.as_f64(), text) {
                (Some(n), _, _) => Some(n),
                (_, Some(f), _) => whole(f),
                (_, _, Some(t)) => t.parse::<i64>().ok().or_else(|| t.parse::<f64>().ok().and_then(whole)),
                _ => None,
            };
            match n {
                Some(n) if external || n >= 0 => {
                    if value.as_i64() == Some(n) {
                        Fit::Same
                    } else {
                        Fit::Change(n.into())
                    }
                }
                _ if external && value.is_u64() => Fit::Same,
                _ => Fit::Wrong(if external { "un número entero" } else { "un número entero, 0 o mayor" }),
            }
        }
        "number" => match (value.is_number(), text.and_then(|t| t.parse::<f64>().ok()).and_then(serde_json::Number::from_f64)) {
            (true, _) => Fit::Same,
            (_, Some(n)) => Fit::Change(Value::Number(n)),
            _ => Fit::Wrong("un número"),
        },
        "boolean" => match (value.is_boolean(), text.map(str::to_lowercase).as_deref()) {
            (true, _) => Fit::Same,
            (_, Some("true")) => Fit::Change(true.into()),
            (_, Some("false")) => Fit::Change(false.into()),
            _ => Fit::Wrong("true o false"),
        },
        "string" => match value {
            Value::String(_) => Fit::Same,
            Value::Object(_) | Value::Array(_) => {
                Fit::Change(serde_json::to_string_pretty(value).unwrap_or_else(|_| value.to_string()).into())
            }
            other => Fit::Change(other.to_string().into()),
        },
        "array" | "object" => match text.and_then(|t| serde_json::from_str::<Value>(t).ok()) {
            Some(v) if (kind == "array" && v.is_array()) || (kind == "object" && v.is_object()) => Fit::Change(v),
            _ => Fit::Same,
        },
        _ => Fit::Same,
    }
}

fn whole(f: f64) -> Option<i64> {
    (f.fract() == 0.0 && f.abs() < 1e15).then_some(f as i64)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn norm(tool: &str, args: Value) -> Value {
        serde_json::from_str(&normalize(tool, &args.to_string(), &[]).unwrap()).unwrap()
    }

    #[test]
    fn text_values_become_the_type_the_tool_expects() {
        assert_eq!(
            norm("read_file", json!({ "path": "a.rs", "start_line": "120", "end_line": 140.0 })),
            json!({ "path": "a.rs", "start_line": 120, "end_line": 140 })
        );
        assert_eq!(
            norm("search_code", json!({ "query": 8090, "regex": "True", "case_sensitive": "" })),
            json!({ "query": "8090", "regex": true })
        );
        assert_eq!(norm("read_file", json!({ "path": "a", "start_line": null })), json!({ "path": "a" }));
        // Lo correcto no se toca
        let ok = r#"{ "path":"a",  "start_line":3 }"#;
        assert_eq!(normalize("read_file", ok, &[]).unwrap(), ok);
    }

    #[test]
    fn a_value_that_cannot_be_fixed_is_reported_instead_of_ignored() {
        for bad in [json!("abc"), json!(-4), json!("10-20"), json!([1])] {
            let e = normalize("read_file", &json!({ "path": "a", "start_line": bad }).to_string(), &[]).unwrap_err();
            assert!(e.starts_with("[ERROR") && e.contains("start_line"), "{}", e);
        }
        assert!(normalize("apply_diff", r#"{"path":"a","search":"x","replace":"y","replace_all":"quizá"}"#, &[]).is_err());
    }

    #[test]
    fn external_tools_use_their_own_schema() {
        let schema = json!({ "type": "function", "function": { "name": "mcp__x__wait", "parameters": { "type": "object",
            "properties": { "offset": { "type": "integer" }, "time": { "type": "number" }, "tag": { "type": ["string", "null"] }, "ref": { "type": "string" } } } } });
        let out = normalize("mcp__x__wait", r#"{"offset":"-2","time":"1.5","tag":null,"ref":null}"#, &[schema]).unwrap();
        assert_eq!(serde_json::from_str::<Value>(&out).unwrap(), json!({ "offset": -2, "time": 1.5, "tag": null, "ref": null }));
        assert_eq!(normalize("mcp__y__z", r#"{"a":"1"}"#, &[]).unwrap(), r#"{"a":"1"}"#);
    }
}
