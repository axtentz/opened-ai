//! Utilidades de archivo seguras: escritura atómica, preservación de EOL/BOM y el motor
//! SEARCH/REPLACE de `apply_diff` (exacto → único, con fallback flexible por espacios).

use std::fs;
use std::io::{self, Write};
use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};

use crate::tools::web_fetch::CP1252;

static TMP_COUNTER: AtomicU64 = AtomicU64::new(0);

/// Escribe `bytes` en `path` de forma atómica (archivo temporal en el mismo directorio + rename).
/// Si el proceso muere a mitad de escritura, el archivo original queda intacto.
pub fn atomic_write(path: &Path, bytes: &[u8]) -> io::Result<()> {
    let parent = path.parent().filter(|p| !p.as_os_str().is_empty()).unwrap_or(Path::new("."));
    fs::create_dir_all(parent)?;
    let name = path
        .file_name()
        .map(|n| n.to_string_lossy().to_string())
        .unwrap_or_else(|| "file".to_string());
    let tmp = parent.join(format!(
        ".{}.oai-tmp-{}-{}",
        name,
        std::process::id(),
        TMP_COUNTER.fetch_add(1, Ordering::Relaxed)
    ));
    let result = (|| {
        let mut f = fs::File::create(&tmp)?;
        f.write_all(bytes)?;
        f.sync_all()?;
        drop(f);
        if let Ok(meta) = fs::metadata(path) {
            let _ = fs::set_permissions(&tmp, meta.permissions());
        }
        fs::rename(&tmp, path)
    })();
    if result.is_err() {
        let _ = fs::remove_file(&tmp);
    }
    result
}

/// Archivo de texto con su contenido normalizado a `\n` y el estilo original recordado.
pub struct TextFile {
    pub content: String,
    pub crlf: bool,
    pub bom: bool,
    pub encoding: Encoding,
}

/// Codificación del archivo en disco: al guardar se respeta.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Encoding {
    Utf8,
    /// `true`: little-endian, lo que escribe `>` en Windows PowerShell.
    Utf16(bool),
    Cp1252,
}

/// Texto de unos bytes y su codificación; error si no son texto. Conserva el BOM.
pub fn decode_text(bytes: Vec<u8>) -> io::Result<(String, Encoding)> {
    let bad = |why: &str| io::Error::new(io::ErrorKind::InvalidData, why.to_string());
    if let [a @ (0xff | 0xfe), b @ (0xff | 0xfe), ..] = bytes[..] {
        if a != b && bytes.len() % 2 == 0 {
            let little = a == 0xff;
            let units: Vec<u16> = bytes.as_chunks::<2>().0.iter().map(|p| if little { u16::from_le_bytes(*p) } else { u16::from_be_bytes(*p) }).collect();
            return String::from_utf16(&units).ok().filter(|t| !t.contains('\0')).map(|t| (t, Encoding::Utf16(little))).ok_or_else(|| bad("archivo binario"));
        }
    }
    if is_probably_binary(&bytes) {
        return Err(bad("archivo binario"));
    }
    String::from_utf8(bytes).map(|t| (t, Encoding::Utf8)).or_else(|e| {
        let bytes = e.into_bytes();
        // Ni un texto lleva caracteres de control ni Windows-1252 usa estos cinco
        if bytes.iter().any(|b| matches!(b, 0..=8 | 0x0b | 0x0e..=0x1a | 0x1c..=0x1f | 0x7f | 0x81 | 0x8d | 0x8f | 0x90 | 0x9d)) {
            return Err(bad("no es un archivo de texto"));
        }
        let text = bytes.iter().map(|b| if (0x80..=0x9f).contains(b) { CP1252[(b - 0x80) as usize] } else { *b as char }).collect();
        Ok((text, Encoding::Cp1252))
    })
}

fn to_cp1252(text: &str) -> Option<Vec<u8>> {
    text.chars()
        .map(|c| match c as u32 {
            n @ (0..=0x7f | 0xa0..=0xff) => Some(n as u8),
            _ => CP1252.iter().position(|x| *x == c).map(|i| 0x80 + i as u8),
        })
        .collect()
}

/// Aviso si `content` no cabe en la codificación del archivo y por eso se guarda en UTF-8.
pub fn encoding_note(original: &TextFile, content: &str) -> &'static str {
    if original.encoding == Encoding::Cp1252 && to_cp1252(content).is_none() {
        "\n[AVISO]: el archivo era Windows-1252 y el texto nuevo lleva caracteres que no admite; se guardó en UTF-8."
    } else {
        ""
    }
}

pub fn is_probably_binary(bytes: &[u8]) -> bool {
    bytes.iter().take(8192).any(|&b| b == 0)
}

pub fn read_text(path: &Path) -> io::Result<TextFile> {
    let (mut text, encoding) = decode_text(fs::read(path)?)?;
    let bom = text.starts_with('\u{feff}');
    if bom {
        text.remove(0);
    }
    let crlf_count = text.matches("\r\n").count();
    let lf_count = text.matches('\n').count();
    let crlf = crlf_count > 0 && crlf_count * 2 >= lf_count;
    Ok(TextFile {
        content: text.replace("\r\n", "\n"),
        crlf,
        bom,
        encoding,
    })
}

/// Serializa `content` (con `\n`) respetando el EOL y BOM originales del archivo.
pub fn encode_like(original: &TextFile, content: &str) -> Vec<u8> {
    let body = if original.crlf {
        content.replace("\r\n", "\n").replace('\n', "\r\n")
    } else {
        content.to_string()
    };
    let body = if original.bom { format!("\u{feff}{}", body) } else { body };
    match original.encoding {
        Encoding::Utf16(true) => body.encode_utf16().flat_map(u16::to_le_bytes).collect(),
        Encoding::Utf16(false) => body.encode_utf16().flat_map(u16::to_be_bytes).collect(),
        Encoding::Cp1252 => to_cp1252(&body).unwrap_or_else(|| body.into_bytes()),
        Encoding::Utf8 => body.into_bytes(),
    }
}

#[derive(Debug, PartialEq, Eq)]
pub enum DiffMatch {
    Exact,
    /// Coincidencia ignorando espacios al inicio/fin de cada línea (re-indentado al estilo del archivo).
    Whitespace,
}

#[derive(Debug, PartialEq, Eq)]
pub enum DiffError {
    EmptySearch,
    NotFound,
    /// El bloque aparece varias veces; incluye las líneas (1-based) de cada aparición.
    Ambiguous(Vec<usize>),
}

/// Quita prefijos de numeración `  12 | ` que el modelo copia de la salida de `read_file`,
/// solo si TODAS las líneas no vacías los tienen.
fn strip_line_number_prefixes(block: &str) -> Option<String> {
    let re = regex::Regex::new(r"^\s*\d+\s\|\s?").ok()?;
    let lines: Vec<&str> = block.split('\n').collect();
    let non_empty: Vec<&&str> = lines.iter().filter(|l| !l.trim().is_empty()).collect();
    if non_empty.is_empty() || !non_empty.iter().all(|l| re.is_match(l)) {
        return None;
    }
    Some(
        lines
            .iter()
            .map(|l| re.replace(l, "").to_string())
            .collect::<Vec<_>>()
            .join("\n"),
    )
}

fn line_of_offset(text: &str, byte_offset: usize) -> usize {
    text[..byte_offset].matches('\n').count() + 1
}

fn leading_ws(s: &str) -> &str {
    &s[..s.len() - s.trim_start().len()]
}

/// Estilo de indentación dominante de un bloque: tabs (Go, Makefiles) o N espacios.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum IndentStyle {
    Tabs,
    Spaces(usize),
}

impl IndentStyle {
    /// `None` si ninguna línea está indentada.
    fn detect<'a>(lines: impl Iterator<Item = &'a str>) -> Option<Self> {
        let (mut tabs, mut spaces) = (0usize, 0usize);
        let mut unit = 0usize;
        for l in lines.filter(|l| !l.trim().is_empty()) {
            let ws = leading_ws(l);
            if ws.starts_with('\t') {
                tabs += 1;
            } else if ws.starts_with(' ') {
                spaces += 1;
                unit = gcd(unit, ws.len());
            }
        }
        match (tabs, spaces) {
            (0, 0) => None,
            (t, s) if t >= s => Some(IndentStyle::Tabs),
            // Alineaciones de 1 espacio (` * ` en comentarios) no definen la unidad
            _ => Some(IndentStyle::Spaces(if (2..=8).contains(&unit) { unit } else { 4 })),
        }
    }

    fn unit(self) -> usize {
        match self {
            IndentStyle::Tabs => 4,
            IndentStyle::Spaces(n) => n,
        }
    }

    /// Niveles de indentación de `ws` (un tab cuenta como un nivel).
    fn levels(self, ws: &str) -> usize {
        let unit = self.unit();
        let width: usize = ws.chars().map(|c| if c == '\t' { unit } else { 1 }).sum();
        width / unit
    }

    fn render(self, levels: usize) -> String {
        match self {
            IndentStyle::Tabs => "\t".repeat(levels),
            IndentStyle::Spaces(n) => " ".repeat(n * levels),
        }
    }
}

fn gcd(a: usize, b: usize) -> usize {
    if b == 0 {
        a
    } else {
        gcd(b, a % b)
    }
}

/// Aplica un SEARCH/REPLACE sobre `original` (normalizado a `\n`).
/// - `search` vacío → error (antes insertaba al inicio del archivo).
/// - Coincidencia exacta múltiple → `Ambiguous` salvo `replace_all`.
/// - Sin coincidencia exacta → intenta coincidencia por líneas ignorando espacios (debe ser única).
pub fn apply_search_replace(
    original: &str,
    search: &str,
    replace: &str,
    replace_all: bool,
) -> Result<(String, DiffMatch, usize), DiffError> {
    let mut search = search.replace("\r\n", "\n");
    let mut replace = replace.replace("\r\n", "\n");
    if search.trim().is_empty() {
        return Err(DiffError::EmptySearch);
    }

    if !original.contains(&search) {
        if let Some(s) = strip_line_number_prefixes(&search) {
            if original.contains(&s) || !s.trim().is_empty() {
                search = s;
                if let Some(r) = strip_line_number_prefixes(&replace) {
                    replace = r;
                }
            }
        }
    }

    // 1) Exacto
    let hits: Vec<usize> = original.match_indices(&search).map(|(i, _)| i).collect();
    if hits.len() == 1 || (replace_all && !hits.is_empty()) {
        let updated = if replace_all {
            original.replace(&search, &replace)
        } else {
            original.replacen(&search, &replace, 1)
        };
        return Ok((updated, DiffMatch::Exact, hits.len()));
    }
    if hits.len() > 1 {
        return Err(DiffError::Ambiguous(
            hits.iter().map(|&i| line_of_offset(original, i)).collect(),
        ));
    }

    // 2) Flexible por líneas (ignora indentación y espacios finales)
    let orig_lines: Vec<&str> = original.split('\n').collect();
    let search_trimmed = search.trim_matches('\n');
    let s_lines: Vec<&str> = search_trimmed.split('\n').collect();
    if s_lines.is_empty() {
        return Err(DiffError::NotFound);
    }
    let s_norm: Vec<&str> = s_lines.iter().map(|l| l.trim()).collect();
    let mut matches_at = Vec::new();
    if orig_lines.len() >= s_norm.len() {
        for start in 0..=(orig_lines.len() - s_norm.len()) {
            if s_norm
                .iter()
                .enumerate()
                .all(|(k, sl)| orig_lines[start + k].trim() == *sl)
            {
                matches_at.push(start);
            }
        }
    }
    match matches_at.len() {
        0 => Err(DiffError::NotFound),
        1 => {
            let start = matches_at[0];
            let end = start + s_norm.len();
            // Re-indentar `replace` con el delta entre la indentación real y la del search
            let first_idx = s_lines.iter().position(|l| !l.trim().is_empty()).unwrap_or(0);
            let search_indent = leading_ws(s_lines[first_idx]).to_string();
            let file_indent = leading_ws(orig_lines[start + first_idx]).to_string();
            let replace_trimmed = replace.trim_matches('\n');
            let model_style = IndentStyle::detect(s_lines.iter().copied().chain(replace_trimmed.split('\n')));
            let file_style = IndentStyle::detect(orig_lines[start..end].iter().copied())
                .or_else(|| IndentStyle::detect(orig_lines.iter().copied()));
            // Estilos distintos (p. ej. el modelo manda 4 espacios y el archivo Go usa tabs):
            // se convierte por niveles para no dejar indentación mezclada (`\t    x`).
            let convert = match (model_style, file_style) {
                (Some(m), Some(f)) if m != f => Some((m, f)),
                _ => None,
            };
            let new_lines: Vec<String> = if replace_trimmed.is_empty() {
                Vec::new()
            } else {
                replace_trimmed
                    .split('\n')
                    .map(|l| {
                        if l.trim().is_empty() {
                            String::new()
                        } else if let Some((m, f)) = convert {
                            let rel = m.levels(leading_ws(l)) as isize - m.levels(&search_indent) as isize;
                            let base = f.levels(&file_indent) as isize;
                            format!("{}{}", f.render((base + rel).max(0) as usize), l.trim_start())
                        } else if let Some(rest) = l.strip_prefix(search_indent.as_str()) {
                            format!("{}{}", file_indent, rest)
                        } else {
                            l.to_string()
                        }
                    })
                    .collect()
            };
            let mut out: Vec<String> = orig_lines[..start].iter().map(|s| s.to_string()).collect();
            out.extend(new_lines);
            out.extend(orig_lines[end..].iter().map(|s| s.to_string()));
            Ok((out.join("\n"), DiffMatch::Whitespace, 1))
        }
        _ => Err(DiffError::Ambiguous(matches_at.iter().map(|i| i + 1).collect())),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn windows_encodings_are_read_and_kept_when_saving() {
        let dir = std::env::temp_dir().join(format!("oai-enc-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let p = dir.join("a.txt");
        let utf16 = |t: &str, le: bool| -> Vec<u8> { t.encode_utf16().flat_map(|u| if le { u.to_le_bytes() } else { u.to_be_bytes() }).collect() };
        for (bytes, encoding) in [
            (utf16("\u{feff}año 5 €\r\nfin\r\n", true), Encoding::Utf16(true)),
            (utf16("\u{feff}año 5 €\r\nfin\r\n", false), Encoding::Utf16(false)),
            (b"a\xf1o 5 \x80\r\nfin\r\n".to_vec(), Encoding::Cp1252),
            ("año 5 €\r\nfin\r\n".as_bytes().to_vec(), Encoding::Utf8),
        ] {
            fs::write(&p, &bytes).unwrap();
            let t = read_text(&p).unwrap();
            assert_eq!((t.content.as_str(), t.encoding), ("año 5 €\nfin\n", encoding));
            assert_eq!(encode_like(&t, &t.content), bytes, "{:?}", encoding);
            // Lo que no cabe en Windows-1252 no se pierde: pasa a UTF-8 y se avisa
            let (back, _) = decode_text(encode_like(&t, "→ año\n")).unwrap();
            assert_eq!(back.trim_start_matches('\u{feff}'), "→ año\r\n");
            assert_eq!(encoding_note(&t, "→").is_empty(), encoding != Encoding::Cp1252);
        }
        for binary in [&b"\x89PNG\r\n\x1a\n\0\0"[..], b"\xff\xfe\0\0a\0", b"\xe9\x01\x02"] {
            fs::write(&p, binary).unwrap();
            assert!(read_text(&p).is_err(), "{:?}", binary);
        }
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn rejects_empty_and_ambiguous_search() {
        assert_eq!(apply_search_replace("a\nb\n", "", "x", false), Err(DiffError::EmptySearch));
        assert_eq!(apply_search_replace("a\nb\n", "  \n", "x", false), Err(DiffError::EmptySearch));
        let dup = "fn x() {}\nfn y() {}\nfn x() {}\n";
        assert_eq!(
            apply_search_replace(dup, "fn x() {}", "fn z() {}", false),
            Err(DiffError::Ambiguous(vec![1, 3]))
        );
        let (out, _, n) = apply_search_replace(dup, "fn x() {}", "fn z() {}", true).unwrap();
        assert_eq!(n, 2);
        assert_eq!(out, "fn z() {}\nfn y() {}\nfn z() {}\n");
    }

    #[test]
    fn whitespace_flexible_match_reindents() {
        let orig = "impl A {\n    fn one() -> i32 {\n        1\n    }\n}\n";
        let search = "fn one() -> i32 {\n    1\n}";
        let replace = "fn one() -> i32 {\n    10\n}";
        let (out, kind, _) = apply_search_replace(orig, search, replace, false).unwrap();
        assert_eq!(kind, DiffMatch::Whitespace);
        assert_eq!(out, "impl A {\n    fn one() -> i32 {\n        10\n    }\n}\n");
    }

    #[test]
    fn spaces_from_model_become_tabs_in_go_file() {
        // gofmt: tabs. El modelo pequeño manda 4 espacios en search y replace (con anidación).
        let orig = "package main\n\nfunc sum(xs []int) int {\n\ttotal := 0\n\tfor _, x := range xs {\n\t\ttotal += x\n\t}\n\treturn total\n}\n";
        let search = "    for _, x := range xs {\n        total += x\n    }";
        let replace = "    for _, x := range xs {\n        if x > 0 {\n            total += x\n        }\n    }";
        let (out, kind, _) = apply_search_replace(orig, search, replace, false).unwrap();
        assert_eq!(kind, DiffMatch::Whitespace);
        assert_eq!(
            out,
            "package main\n\nfunc sum(xs []int) int {\n\ttotal := 0\n\tfor _, x := range xs {\n\t\tif x > 0 {\n\t\t\ttotal += x\n\t\t}\n\t}\n\treturn total\n}\n"
        );
        assert!(!out.contains("\t "), "sin indentación mezclada");
    }

    #[test]
    fn tabs_from_model_become_spaces_and_same_style_is_untouched() {
        let orig = "def f():\n    if a:\n        return 1\n    return 0\n";
        let search = "\tif a:\n\t\treturn 1";
        let replace = "\tif a:\n\t\tlog()\n\t\treturn 1";
        let (out, _, _) = apply_search_replace(orig, search, replace, false).unwrap();
        assert_eq!(out, "def f():\n    if a:\n        log()\n        return 1\n    return 0\n");

        // Mismo estilo, distinta profundidad: se conserva el comportamiento por prefijo
        let orig = "impl A {\n    fn one() {\n        x();\n    }\n}\n";
        let (out, _, _) = apply_search_replace(orig, "fn one() {\n    x();\n}", "fn one() {\n    y();\n}", false).unwrap();
        assert_eq!(out, "impl A {\n    fn one() {\n        y();\n    }\n}\n");
    }

    #[test]
    fn strips_read_file_line_numbers() {
        let orig = "let a = 1;\nlet b = 2;\n";
        let search = "   1 | let a = 1;\n   2 | let b = 2;";
        let replace = "   1 | let a = 10;\n   2 | let b = 2;";
        let (out, _, _) = apply_search_replace(orig, search, replace, false).unwrap();
        assert_eq!(out, "let a = 10;\nlet b = 2;\n");
    }

    #[test]
    fn preserves_crlf_and_bom_and_writes_atomically() {
        let dir = std::env::temp_dir().join(format!("oai_fsutil_{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let p = dir.join("win.txt");
        fs::write(&p, "\u{feff}a\r\nb\r\n").unwrap();
        let tf = read_text(&p).unwrap();
        assert!(tf.crlf && tf.bom);
        assert_eq!(tf.content, "a\nb\n");
        let (updated, _, _) = apply_search_replace(&tf.content, "b", "c", false).unwrap();
        atomic_write(&p, &encode_like(&tf, &updated)).unwrap();
        assert_eq!(fs::read(&p).unwrap(), "\u{feff}a\r\nc\r\n".as_bytes());
        let _ = fs::remove_dir_all(&dir);
    }
}
