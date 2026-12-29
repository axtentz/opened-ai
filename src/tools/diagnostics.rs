use crate::tools::proc;
use std::fs;
use std::path::Path;
use std::time::Duration;

const CHECK_TIMEOUT: Duration = Duration::from_secs(20);

/// Ejecuta una validación sintáctica rápida inmediatamente después de `write_file` o `apply_diff`.
/// Si detecta un error de sintaxis, devuelve el detalle exacto para que el subagente lo corrija
/// en el mismo ciclo. Los checks externos (python/node) corren con timeout y sin bloquear tokio.
pub async fn run_post_edit_diagnostics(workspace: &Path, file_path: &Path) -> String {
    let ext = file_path
        .extension()
        .and_then(|e| e.to_str())
        .unwrap_or("")
        .to_lowercase();

    let raw = match fs::read_to_string(file_path) {
        Ok(c) => c,
        Err(e) => return format!("⚠️ [Diagnóstico Post-Edición] No se pudo releer el archivo: {}", e),
    };

    match ext.as_str() {
        "json" => match serde_json::from_str::<serde_json::Value>(&raw) {
            Ok(_) => "✅ [Diagnóstico Post-Edición] JSON válido (0 errores sintácticos).".to_string(),
            Err(e) => format!(
                "❌ [Diagnóstico Post-Edición: ERROR JSON] Línea {}, Columna {}: {}\n\
                 👉 Acción requerida: Corrige la sintaxis JSON inmediatamente con `apply_diff`.",
                e.line(),
                e.column(),
                e
            ),
        },
        "yaml" | "yml" => match serde_yaml::from_str::<serde_yaml::Value>(&raw) {
            Ok(_) => "✅ [Diagnóstico Post-Edición] YAML válido (0 errores sintácticos).".to_string(),
            Err(e) => {
                let loc = e
                    .location()
                    .map(|l| format!("Línea {}, Columna {}", l.line(), l.column()))
                    .unwrap_or_else(|| "Ubicación desconocida".to_string());
                format!(
                    "❌ [Diagnóstico Post-Edición: ERROR YAML] {}: {}\n\
                     👉 Acción requerida: Corrige la indentación o sintaxis YAML con `apply_diff`.",
                    loc, e
                )
            }
        },
        "py" => {
            // `ast.parse` no genera __pycache__ en el workspace (a diferencia de py_compile).
            let path_str = file_path.to_string_lossy().to_string();
            let script = "import ast,sys;ast.parse(open(sys.argv[1],encoding='utf-8').read(),sys.argv[1])";
            for py in ["python3", "python"] {
                if let Ok(out) =
                    proc::run_args(py, &["-c", script, &path_str], workspace, CHECK_TIMEOUT).await
                {
                    if out.timed_out {
                        break;
                    }
                    if out.code == Some(0) {
                        return "✅ [Diagnóstico Post-Edición] Sintaxis Python verificada (`ast.parse` OK).".to_string();
                    }
                    let tail: String = out
                        .stderr
                        .lines()
                        .rev()
                        .take(4)
                        .collect::<Vec<_>>()
                        .into_iter()
                        .rev()
                        .collect::<Vec<_>>()
                        .join("\n");
                    if tail.contains("SyntaxError") || tail.contains("IndentationError") {
                        return format!(
                            "❌ [Diagnóstico Post-Edición: SYNTAX ERROR PYTHON]\n{}\n\
                             👉 Acción requerida: Corrige el error de sintaxis antes de continuar.",
                            tail
                        );
                    }
                    // Intérprete no usable (alias de Microsoft Store, etc.) → probar el siguiente
                }
            }
            match check_balanced_delimiters(&raw, Lang::Python) {
                Some(err) => format!(
                    "❌ [Diagnóstico Post-Edición: ERROR PYTHON] {}\n\
                     👉 Acción requerida: Corrige los delimitadores desbalanceados.",
                    err
                ),
                None => "✅ [Diagnóstico Post-Edición] Delimitadores Python balanceados OK.".to_string(),
            }
        }
        "js" | "mjs" | "cjs" => {
            let path_str = file_path.to_string_lossy().to_string();
            if let Ok(out) = proc::run_args("node", &["--check", &path_str], workspace, CHECK_TIMEOUT).await {
                if !out.timed_out && out.code.is_some() {
                    if out.code != Some(0) {
                        let msg: String = out.stderr.lines().take(6).collect::<Vec<_>>().join("\n");
                        return format!(
                            "❌ [Diagnóstico Post-Edición: SYNTAX ERROR JS (`node --check`)]\n{}\n\
                             👉 Acción requerida: Corrige el error de sintaxis JS.",
                            msg
                        );
                    }
                    return "✅ [Diagnóstico Post-Edición] Sintaxis JavaScript verificada (`node --check` OK).".to_string();
                }
            }
            // Sin Node solo queda el conteo, que una regex como `/\(/` puede engañar: aviso, no error
            match check_balanced_delimiters(&raw, Lang::CLike) {
                Some(err) => suspicious_delimiters(ext.as_str(), &err),
                None => "✅ [Diagnóstico Post-Edición] Delimitadores JavaScript balanceados OK.".to_string(),
            }
        }
        "rs" => match check_balanced_delimiters(&raw, Lang::Rust) {
            Some(err) => format!(
                "❌ [Diagnóstico Post-Edición: DELIMITADORES DESBALANCEADOS (.rs)] {}\n\
                 👉 Acción requerida: Revisa las líneas editadas con `read_file` y corrige con `apply_diff`.",
                err
            ),
            None => "✅ [Diagnóstico Post-Edición] Estructura y delimitadores `.rs` balanceados correctamente.".to_string(),
        },
        "go" => {
            if let Some(err) = check_balanced_delimiters(&raw, Lang::CLike) {
                return format!(
                    "❌ [Diagnóstico Post-Edición: DELIMITADORES DESBALANCEADOS (.go)] {}\n\
                     👉 Acción requerida: Revisa las líneas editadas con `read_file` y corrige con `apply_diff`.",
                    err
                );
            }
            // `gofmt -l -e`: errores de sintaxis (exit != 0) y si el archivo no respeta el formato
            // estándar (tabs). Es rápido y no compila; si no está instalado se omite.
            let path_str = file_path.to_string_lossy().to_string();
            if let Ok(out) = proc::run_args("gofmt", &["-l", "-e", &path_str], workspace, CHECK_TIMEOUT).await {
                if !out.timed_out && out.code.is_some() {
                    if out.code != Some(0) {
                        let msg: String = out.stderr.lines().take(6).collect::<Vec<_>>().join("\n");
                        return format!(
                            "❌ [Diagnóstico Post-Edición: SYNTAX ERROR GO (`gofmt -e`)]\n{}\n\
                             👉 Acción requerida: Corrige el error de sintaxis Go.",
                            msg
                        );
                    }
                    if !out.stdout.trim().is_empty() {
                        return format!(
                            "⚠️ [Diagnóstico Post-Edición] Sintaxis Go OK, pero el formato no es gofmt (indentación con tabs). \
                             Ejecuta `gofmt -w {}` con `shell_exec` antes de terminar.",
                            path_str
                        );
                    }
                    return "✅ [Diagnóstico Post-Edición] Sintaxis y formato Go verificados (`gofmt` OK).".to_string();
                }
            }
            "✅ [Diagnóstico Post-Edición] Estructura y delimitadores `.go` balanceados correctamente.".to_string()
        }
        "ts" | "tsx" | "jsx" | "c" | "cpp" | "h" | "hpp" | "css" | "java" | "cs" | "kt" => {
            let lang = if ext == "css" { Lang::Css } else { Lang::CLike };
            match check_balanced_delimiters(&raw, lang) {
                // Regex y apóstrofos en texto JSX dan falsos positivos
                Some(err) if matches!(ext.as_str(), "ts" | "tsx" | "jsx") => suspicious_delimiters(ext.as_str(), &err),
                Some(err) => format!(
                    "❌ [Diagnóstico Post-Edición: DELIMITADORES DESBALANCEADOS (.{})] {}\n\
                     👉 Acción requerida: Revisa las líneas editadas con `read_file` y corrige con `apply_diff`.",
                    ext, err
                ),
                None => format!(
                    "✅ [Diagnóstico Post-Edición] Estructura y delimitadores `.{}` balanceados correctamente.",
                    ext
                ),
            }
        }
        "html" | "htm" => match check_html_structure(&raw) {
            Some(err) => format!(
                "⚠️ [Diagnóstico Post-Edición: ADVERTENCIA HTML] {}\n\
                 👉 Verifica que las etiquetas principales estén bien cerradas.",
                err
            ),
            None => "✅ [Diagnóstico Post-Edición] Estructura HTML principal verificada OK.".to_string(),
        },
        _ => "✅ [Diagnóstico Post-Edición] Archivo guardado y verificado en disco.".to_string(),
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Lang {
    Rust,
    Python,
    CLike,
    /// Como C pero `//` no es comentario (`url(https://…)`).
    Css,
}

fn suspicious_delimiters(ext: &str, err: &str) -> String {
    format!(
        "⚠️ [Diagnóstico Post-Edición: POSIBLE desbalance (.{})] {}\n\
         Es un conteo aproximado: compruébalo con el compilador o los tests antes de cambiar nada.",
        ext, err
    )
}

/// Verifica `{}`, `[]` y `()` ignorando comentarios y strings. Conoce las particularidades que
/// antes producían falsos positivos: lifetimes de Rust (`'a`) y comentarios `#` de Python.
fn check_balanced_delimiters(src: &str, lang: Lang) -> Option<String> {
    let mut stack: Vec<(char, usize)> = Vec::new();
    let chars: Vec<char> = src.chars().collect();
    let mut i = 0;
    let mut line = 1usize;
    let mut in_string: Option<char> = None;
    let mut in_line_comment = false;
    let mut in_block_comment = false;

    while i < chars.len() {
        let c = chars[i];
        if c == '\n' {
            line += 1;
            in_line_comment = false;
            i += 1;
            continue;
        }
        if in_line_comment {
            i += 1;
            continue;
        }
        if in_block_comment {
            if c == '*' && i + 1 < chars.len() && chars[i + 1] == '/' {
                in_block_comment = false;
                i += 2;
                continue;
            }
            i += 1;
            continue;
        }
        if let Some(quote) = in_string {
            if c == '\\' {
                i += 2;
                continue;
            }
            if c == quote {
                in_string = None;
            }
            i += 1;
            continue;
        }

        if lang == Lang::Python && c == '#' {
            in_line_comment = true;
            i += 1;
            continue;
        }
        if lang != Lang::Python && c == '/' && i + 1 < chars.len() {
            if chars[i + 1] == '/' && lang != Lang::Css {
                in_line_comment = true;
                i += 2;
                continue;
            } else if chars[i + 1] == '*' {
                in_block_comment = true;
                i += 2;
                continue;
            }
        }

        if c == '\'' && lang == Lang::Rust {
            // Literal de carácter (`'x'`, `'\n'`, `'\u{..}'`) o lifetime (`'a`)
            if i + 1 < chars.len() && chars[i + 1] == '\\' {
                if let Some(off) = chars[i + 2..].iter().take(10).position(|&ch| ch == '\'') {
                    i += off + 3;
                    continue;
                }
            } else if i + 2 < chars.len() && chars[i + 2] == '\'' {
                i += 3;
                continue;
            }
            i += 1;
            continue;
        }

        if c == '"' || c == '\'' || (c == '`' && lang == Lang::CLike) {
            in_string = Some(c);
            i += 1;
            continue;
        }

        match c {
            '{' | '(' | '[' => stack.push((c, line)),
            '}' | ')' | ']' => {
                let expected = match c {
                    '}' => '{',
                    ')' => '(',
                    _ => '[',
                };
                match stack.pop() {
                    Some((open, open_line)) if open != expected => {
                        return Some(format!(
                            "Se encontró '{}' en la línea {}, pero se esperaba cerrar '{}' (abierto en la línea {}).",
                            c, line, open, open_line
                        ));
                    }
                    None => {
                        return Some(format!(
                            "Se encontró '{}' de cierre inesperado en la línea {} sin apertura previa.",
                            c, line
                        ));
                    }
                    _ => {}
                }
            }
            _ => {}
        }
        i += 1;
    }

    stack
        .pop()
        .map(|(open, open_line)| {
            format!(
                "El delimitador '{}' abierto en la línea {} nunca fue cerrado al final del archivo.",
                open, open_line
            )
        })
}

fn check_html_structure(src: &str) -> Option<String> {
    let lower = src.to_lowercase();
    for tag in ["html", "head", "body", "script", "style"] {
        let open_exact = lower.matches(&format!("<{}>", tag)).count()
            + lower.matches(&format!("<{} ", tag)).count()
            + lower.matches(&format!("<{}\n", tag)).count()
            + lower.matches(&format!("<{}\r", tag)).count();
        let close_count = lower.matches(&format!("</{}>", tag)).count();
        if open_exact != close_count {
            return Some(format!(
                "Desbalance en etiqueta `<{}>`: {} apertura(s) vs {} cierre(s) `</{}>`.",
                tag, open_exact, close_count, tag
            ));
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rust_lifetimes_and_chars_are_not_strings() {
        let src = "fn x<'a>(s: &'a str) -> char {\n    let c = '{';\n    let n = '\\n';\n    'outer: loop { break 'outer; }\n    c\n}\n";
        assert_eq!(check_balanced_delimiters(src, Lang::Rust), None);
        assert!(check_balanced_delimiters("fn x() {", Lang::Rust).is_some());
    }

    #[test]
    fn python_hash_comments_with_apostrophes() {
        let src = "def f():\n    # don't break (\n    return [1, 2]\n";
        assert_eq!(check_balanced_delimiters(src, Lang::Python), None);
    }
}
