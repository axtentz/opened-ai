//! `copy_code`: el modelo decide qué código va a dónde y el programa lo copia exacto. Un modelo local que
//! reescribe miles de líneas de memoria se queda sin sitio, las olvida o las inventa.
//!
//! En JavaScript/TypeScript, Python y Rust revisa los choques de nombres antes de escribir. Ante la duda
//! no escribe: explica qué pasa y decide el modelo. Los archivos de origen nunca cambian.

use regex::Regex;
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::path::{Component, Path, PathBuf};
use std::sync::OnceLock;

#[derive(Debug, Clone, Copy, PartialEq)]
enum Lang {
    Js,
    Py,
    Rs,
}

fn lang_of(path: &Path) -> Option<Lang> {
    match path.extension()?.to_str()?.to_lowercase().as_str() {
        "js" | "mjs" | "cjs" | "jsx" | "ts" | "mts" | "cts" | "tsx" => Some(Lang::Js),
        "py" | "pyi" => Some(Lang::Py),
        "rs" => Some(Lang::Rs),
        _ => None,
    }
}

// ---------------------------------------------------------------------------------------------
// Lectura del código en piezas
// ---------------------------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq)]
enum Kind {
    Id,
    /// Texto literal; `true` si puede llevar variables dentro (`f"{x}"`, `println!("{x}")`).
    Str(bool),
    Comment,
    Punct(char),
}

#[derive(Debug, Clone, Copy)]
struct Tok {
    kind: Kind,
    a: usize,
    b: usize,
    depth: usize,
    /// Posición del paréntesis o llave que la contiene.
    open: Option<usize>,
}

fn is_word(c: char) -> bool {
    c.is_alphanumeric() || c == '_' || c == '$'
}

fn lex(lang: Lang, src: &str) -> Result<Vec<Tok>, String> {
    let mut toks: Vec<Tok> = Vec::new();
    // Posición del que abre y si es el `${` de una plantilla de JavaScript
    let mut stack: Vec<(usize, char)> = Vec::new();
    let line_of = |at: usize| src[..at].matches('\n').count() + 1;
    let find = |from: usize, what: &str| src[from..].find(what).map(|i| from + i + what.len());
    let mut i = 0;
    // Avanza por el texto de una plantilla; devuelve dónde acaba y si se detuvo en `${`
    let template = |mut j: usize| -> Result<(usize, bool), String> {
        let bytes = src.as_bytes();
        while j < bytes.len() {
            match bytes[j] {
                b'\\' => j += 2,
                b'`' => return Ok((j + 1, false)),
                b'$' if bytes.get(j + 1) == Some(&b'{') => return Ok((j, true)),
                _ => j += 1,
            }
        }
        Err("una plantilla de texto sin cerrar".into())
    };
    let quoted = |start: usize, q: char| -> Result<usize, String> {
        let mut it = src[start..].char_indices();
        while let Some((k, c)) = it.next() {
            if c == '\\' {
                it.next();
            } else if c == q {
                return Ok(start + k + 1);
            } else if c == '\n' && lang != Lang::Rs {
                break;
            }
        }
        Err(format!("un texto sin cerrar en la línea {}", line_of(start)))
    };
    while i < src.len() {
        let c = src[i..].chars().next().unwrap();
        let rest = &src[i..];
        let (depth, open) = (stack.len(), stack.last().map(|s| s.0));
        let can_be_regex = lang == Lang::Js && c == '/' && regex_can_start(&toks, src);
        let mut push = |kind, b| toks.push(Tok { kind, a: i, b, depth, open });
        if c.is_whitespace() {
            i += c.len_utf8();
            continue;
        }
        let comment = match lang {
            Lang::Py if c == '#' => Some(rest.find('\n').map_or(src.len(), |n| i + n)),
            Lang::Js | Lang::Rs if rest.starts_with("//") => Some(rest.find('\n').map_or(src.len(), |n| i + n)),
            Lang::Js if rest.starts_with("/*") => Some(find(i + 2, "*/").ok_or("un comentario sin cerrar")?),
            Lang::Js if i == 0 && rest.starts_with("#!") => Some(rest.find('\n').unwrap_or(src.len())),
            Lang::Rs if rest.starts_with("/*") => {
                let (mut level, mut j) = (1, i + 2);
                while level > 0 {
                    let (o, e) = (src[j..].find("/*"), src[j..].find("*/").ok_or("un comentario sin cerrar")?);
                    match o.filter(|o| *o < e) {
                        Some(o) => (level, j) = (level + 1, j + o + 2),
                        None => (level, j) = (level - 1, j + e + 2),
                    }
                }
                Some(j)
            }
            _ => None,
        };
        if let Some(b) = comment {
            push(Kind::Comment, b);
            i = b;
            continue;
        }
        if is_word(c) {
            let b = rest.find(|c| !is_word(c)).map_or(src.len(), |n| i + n);
            let (word, next) = (&src[i..b], src[b..].chars().next().unwrap_or(' '));
            let prefix = word.to_lowercase();
            if lang == Lang::Rs && matches!(word, "r" | "br" | "cr") && (next == '"' || next == '#') {
                let hashes = src[b..].chars().take_while(|c| *c == '#').count();
                if src[b + hashes..].starts_with('"') {
                    let end = format!("\"{}", "#".repeat(hashes));
                    let e = find(b + hashes + 1, &end).ok_or("un texto sin cerrar")?;
                    push(Kind::Str(true), e);
                    i = e;
                    continue;
                }
            }
            let py_text = lang == Lang::Py && (next == '"' || next == '\'') && matches!(prefix.as_str(), "r" | "b" | "u" | "f" | "br" | "rb" | "fr" | "rf");
            if py_text {
                let e = py_string(src, b).ok_or_else(|| format!("un texto sin cerrar en la línea {}", line_of(i)))?;
                push(Kind::Str(prefix.contains('f')), e);
                i = e;
                continue;
            }
            // Un número no es un nombre
            push(if c.is_ascii_digit() { Kind::Punct('0') } else { Kind::Id }, b);
            i = b;
            continue;
        }
        match c {
            '"' | '\'' if lang == Lang::Py => {
                let e = py_string(src, i).ok_or_else(|| format!("un texto sin cerrar en la línea {}", line_of(i)))?;
                push(Kind::Str(false), e);
                i = e;
            }
            '"' | '\'' if lang == Lang::Js => {
                let e = quoted(i + 1, c)?;
                push(Kind::Str(false), e);
                i = e;
            }
            '"' => {
                let e = quoted(i + 1, c)?;
                push(Kind::Str(true), e);
                i = e;
            }
            '\'' => {
                // Rust: carácter (`'a'`, `'\n'`) o tiempo de vida (`'a`)
                let mut it = rest.chars().skip(1);
                let (x, y) = (it.next().unwrap_or(' '), it.next().unwrap_or(' '));
                let e = if x == '\\' {
                    quoted(i + 1, '\'')?
                } else if y == '\'' {
                    i + 2 + x.len_utf8()
                } else {
                    rest[1..].find(|c| !is_word(c)).map_or(src.len(), |n| i + 1 + n)
                };
                push(Kind::Str(false), e);
                i = e;
            }
            '`' if lang == Lang::Js => {
                let (e, code) = template(i + 1)?;
                push(Kind::Str(false), e);
                if code {
                    stack.push((toks.len(), '$'));
                    toks.push(Tok { kind: Kind::Punct('$'), a: e, b: e + 2, depth, open });
                    i = e + 2;
                } else {
                    i = e;
                }
            }
            '/' if can_be_regex => {
                let (mut class, mut end) = (false, None);
                let mut it = rest.char_indices().skip(1);
                while let Some((k, c)) = it.next() {
                    match c {
                        '\\' => drop(it.next()),
                        '\n' => break,
                        '[' => class = true,
                        ']' => class = false,
                        '/' if !class => {
                            end = Some(i + k + 1);
                            break;
                        }
                        _ => {}
                    }
                }
                let e = end.unwrap_or(i + 1);
                push(if end.is_some() { Kind::Str(false) } else { Kind::Punct('/') }, e);
                i = e;
            }
            '(' | '[' | '{' => {
                push(Kind::Punct(c), i + 1);
                stack.push((toks.len() - 1, c));
                i += 1;
            }
            ')' | ']' | '}' => {
                let (at, opener) = stack.pop().ok_or_else(|| format!("un `{}` de más en la línea {}", c, line_of(i)))?;
                if !matches!((opener, c), ('(', ')') | ('[', ']') | ('{', '}') | ('$', '}')) {
                    return Err(format!("un `{}` que no corresponde en la línea {}", c, line_of(i)));
                }
                let (depth, open) = (toks[at].depth, toks[at].open);
                toks.push(Tok { kind: Kind::Punct(c), a: i, b: i + 1, depth, open });
                i += 1;
                if opener == '$' {
                    let (e, code) = template(i)?;
                    toks.push(Tok { kind: Kind::Str(false), a: i, b: e, depth, open });
                    i = e;
                    if code {
                        stack.push((toks.len(), '$'));
                        toks.push(Tok { kind: Kind::Punct('$'), a: e, b: e + 2, depth, open });
                        i += 2;
                    }
                }
            }
            _ => {
                push(Kind::Punct(c), i + c.len_utf8());
                i += c.len_utf8();
            }
        }
    }
    match stack.last() {
        Some((at, c)) => Err(format!("un `{}` sin cerrar en la línea {}", c, line_of(toks[*at].a))),
        None => Ok(toks),
    }
}

fn py_string(src: &str, at: usize) -> Option<usize> {
    let q = &src[at..at + 1];
    let triple = q.repeat(3);
    let long = src[at..].starts_with(&triple);
    let end = if long { triple.as_str() } else { q };
    let mut j = at + end.len();
    while j < src.len() {
        if src[j..].starts_with(end) {
            return Some(j + end.len());
        }
        let c = src[j..].chars().next()?;
        if c == '\n' && !long {
            return None;
        }
        j += c.len_utf8();
        if c == '\\' {
            j += src[j..].chars().next()?.len_utf8();
        }
    }
    None
}

fn regex_can_start(toks: &[Tok], src: &str) -> bool {
    match toks.iter().rev().find(|t| t.kind != Kind::Comment) {
        None => true,
        Some(t) => match t.kind {
            Kind::Punct(c) => !matches!(c, ')' | ']' | '}' | '0'),
            Kind::Id => matches!(
                &src[t.a..t.b],
                "return" | "typeof" | "case" | "in" | "of" | "delete" | "void" | "throw" | "new" | "else" | "do" | "await" | "yield"
            ),
            _ => false,
        },
    }
}

#[derive(Debug, Clone, Copy, PartialEq)]
enum Sort {
    Import,
    Decl,
    /// Instrucciones sueltas: se ejecutan al cargar el archivo.
    Loose,
}

#[derive(Debug, Clone)]
struct Item {
    a: usize,
    b: usize,
    sort: Sort,
    names: Vec<String>,
    exported: bool,
    is_class: bool,
    /// Tipo al que pertenece un `impl` de Rust.
    owner: Option<String>,
}

/// Un archivo separado en declaraciones de primer nivel.
#[derive(Debug, Clone)]
struct Unit {
    lang: Lang,
    path: PathBuf,
    src: String,
    toks: Vec<Tok>,
    items: Vec<Item>,
}

impl Unit {
    fn new(lang: Lang, path: &Path, src: &str) -> Result<Self, String> {
        let toks = lex(lang, src)?;
        let mut u = Unit { lang, path: path.to_path_buf(), src: src.to_string(), toks, items: Vec::new() };
        u.split();
        Ok(u)
    }

    fn text(&self, t: &Tok) -> &str {
        &self.src[t.a..t.b]
    }

    fn is(&self, i: usize, c: char) -> bool {
        self.toks.get(i).is_some_and(|t| t.kind == Kind::Punct(c))
    }

    fn id(&self, i: usize) -> Option<&str> {
        self.toks.get(i).filter(|t| t.kind == Kind::Id).map(|t| self.text(t))
    }

    fn next(&self, i: usize) -> Option<usize> {
        (i + 1..self.toks.len()).find(|k| self.toks[*k].kind != Kind::Comment)
    }

    fn prev(&self, i: usize) -> Option<usize> {
        (0..i).rev().find(|k| self.toks[*k].kind != Kind::Comment)
    }

    /// Dos signos seguidos sin nada en medio, como `::` o `==`.
    fn pair(&self, i: usize, a: char, b: char) -> bool {
        self.is(i, a) && self.is(i + 1, b) && self.toks[i].b == self.toks[i + 1].a
    }

    fn range(&self, it: &Item) -> std::ops::Range<usize> {
        let from = self.toks.partition_point(|t| t.a < it.a);
        from..self.toks.partition_point(|t| t.a < it.b)
    }

    /// El código sin comentarios ni espacios, para comparar dos versiones.
    fn code(&self, it: &Item) -> String {
        self.toks[self.range(it)].iter().filter(|t| t.kind != Kind::Comment).map(|t| self.text(t)).collect::<Vec<_>>().join(" ")
    }

    /// Nombres que usa, sin contar propiedades (`x.nombre`).
    fn uses(&self, it: &Item) -> HashSet<&str> {
        self.range(it)
            .filter(|i| self.toks[*i].kind == Kind::Id)
            .filter(|i| self.prev(*i).is_none_or(|p| !self.is(p, '.') || (p > 0 && self.is(p - 1, '.'))))
            .map(|i| self.text(&self.toks[i]))
            .chain(self.toks[self.range(it)].iter().filter(|t| t.kind == Kind::Str(true)).flat_map(|t| self.text(t).split(|c| !is_word(c))))
            .collect()
    }

    fn split(&mut self) {
        let mut starts: Vec<usize> = Vec::new();
        // Comentarios, decoradores y atributos van con lo que tienen debajo
        let mut pending: Option<usize> = None;
        let mut last_end = 0;
        for (i, t) in self.toks.iter().enumerate() {
            let line_start = t.a == 0 || self.src.as_bytes()[t.a - 1] == b'\n';
            let first = line_start && t.depth == 0 && t.a >= last_end;
            last_end = t.b;
            if !first || matches!(t.kind, Kind::Punct(')' | ']' | '}')) {
                if t.kind != Kind::Comment && !self.in_prefix(i, pending) {
                    pending = None;
                }
                continue;
            }
            let leads = t.kind == Kind::Comment
                || matches!((self.lang, t.kind), (Lang::Js | Lang::Py, Kind::Punct('@')))
                || (self.lang == Lang::Rs && self.is(i, '#') && !self.is(i + 1, '!'));
            if leads {
                pending = pending.or(Some(t.a));
                continue;
            }
            if self.continues(i) {
                pending = None;
                continue;
            }
            starts.push(pending.take().unwrap_or(t.a));
        }
        let mut items = Vec::new();
        for (k, a) in starts.iter().enumerate() {
            let end = starts.get(k + 1).copied().unwrap_or(self.src.len());
            let b = a + self.src[*a..end].trim_end().len();
            items.push(self.describe(*a, b));
        }
        // `export { A, B }` publica lo que se declaró aparte
        let listed: HashSet<String> = items
            .iter()
            .filter(|it: &&Item| self.lang == Lang::Js && it.sort == Sort::Loose && it.exported)
            .flat_map(|it| self.uses(it).into_iter().map(str::to_string).collect::<Vec<_>>())
            .collect();
        for it in items.iter_mut().filter(|it| it.names.iter().any(|n| listed.contains(n))) {
            it.exported = true;
        }
        self.items = items;
    }

    /// Sigue siendo parte del decorador o atributo que precede a una declaración.
    fn in_prefix(&self, i: usize, pending: Option<usize>) -> bool {
        let Some(a) = pending else { return false };
        // La línea de este fragmento empieza por `@` o `#[`
        let from = self.toks.partition_point(|t| t.a < a);
        (from..=i).rev().find(|k| self.toks[*k].depth == 0 && (self.toks[*k].a == 0 || self.src.as_bytes()[self.toks[*k].a - 1] == b'\n') && !self.is(*k, ')') && !self.is(*k, ']')).is_some_and(|k| self.is(k, '@') || self.is(k, '#'))
    }

    /// Esta línea, aunque empiece sin sangría, continúa la instrucción anterior.
    fn continues(&self, i: usize) -> bool {
        let word = self.id(i).unwrap_or("");
        let by_word = match self.lang {
            Lang::Js => matches!(word, "else" | "catch" | "finally" | "from" | "extends" | "implements" | "instanceof"),
            Lang::Py => matches!(word, "else" | "elif" | "except" | "finally"),
            Lang::Rs => word == "where",
        };
        if by_word || matches!(self.toks[i].kind, Kind::Punct('{' | '.' | '?' | ':' | '|' | '&' | '=' | ',' | ';' | '*' | '<' | '>')) {
            return true;
        }
        let Some(p) = self.prev(i) else { return false };
        match self.lang {
            Lang::Js => {
                matches!(self.toks[p].kind, Kind::Punct('=' | ',' | '+' | '-' | '*' | '&' | '|' | '?' | ':' | '!' | '.'))
                    || (p > 0 && self.pair(p - 1, '=', '>'))
            }
            Lang::Py => self.is(p, '\\'),
            Lang::Rs => matches!(self.toks[p].kind, Kind::Punct('=' | ',' | '+' | '|' | '&')),
        }
    }

    fn describe(&self, a: usize, b: usize) -> Item {
        let mut it = Item { a, b, sort: Sort::Loose, names: Vec::new(), exported: false, is_class: false, owner: None };
        let r = self.range(&it);
        let end = r.end;
        let mut i = match r.clone().find(|k| self.toks[*k].kind != Kind::Comment) {
            Some(i) => i,
            None => return it,
        };
        if self.lang == Lang::Rs && self.is(i, '#') && self.is(i + 1, '!') {
            return it;
        }
        // Salta decoradores y atributos: hasta la última línea que empieza fuera de ellos
        while self.is(i, '@') || self.is(i, '#') {
            let line_end = |from: usize| {
                (from + 1..end).find(|k| {
                    let t = &self.toks[*k];
                    t.kind != Kind::Comment && t.depth == 0 && !self.is(*k, ')') && !self.is(*k, ']') && self.src[self.toks[*k - 1].b..t.a].contains('\n')
                })
            };
            // Atributo o decorador en la misma línea que la declaración
            let same_line = self.lang != Lang::Py && {
                let open = (i + 1..end).find(|k| self.is(*k, '[') || self.is(*k, '(') || self.toks[*k].kind == Kind::Id && *k > i + 1);
                open.is_some_and(|o| self.toks[o].kind == Kind::Id)
            };
            let after_group = (i + 1..end).find(|k| (self.is(*k, ']') || self.is(*k, ')')) && self.toks[*k].depth == 0).map(|k| k + 1);
            i = match (same_line, after_group.filter(|k| self.toks.get(*k).is_some_and(|t| t.kind != Kind::Comment)), line_end(i)) {
                (false, Some(k), Some(l)) if k < l && self.lang != Lang::Py => k,
                (true, _, _) => i + 2,
                (_, _, Some(l)) => l,
                (_, Some(k), None) => k,
                _ => return it,
            };
        }
        if i >= end {
            return it;
        }
        let mut word = self.id(i).unwrap_or("");
        let step = |i: &mut usize| *i = self.next(*i).unwrap_or(end);
        match self.lang {
            Lang::Js => {
                if word == "import" && !self.is(i + 1, '(') && !self.is(i + 1, '.') {
                    it.sort = Sort::Import;
                    return it;
                }
                let mut default = false;
                while matches!(word, "export" | "default" | "declare" | "abstract" | "async") {
                    it.exported |= word == "export";
                    default |= word == "default";
                    step(&mut i);
                    word = self.id(i).unwrap_or("");
                }
                if word == "const" && self.next(i).and_then(|n| self.id(n)) == Some("enum") {
                    step(&mut i);
                    word = "enum";
                }
                let named = self.next(i).filter(|n| self.is(*n, '*')).and_then(|n| self.next(n)).or(self.next(i)).filter(|n| *n < end);
                match word {
                    "class" | "function" | "interface" | "enum" | "type" | "namespace" => {
                        it.is_class = word != "function";
                        it.names.extend(named.and_then(|n| self.id(n)).map(str::to_string));
                    }
                    "const" | "let" | "var" => it.names = self.declarators(i, end),
                    _ => {}
                }
                if default {
                    it.names.push("default".into());
                }
            }
            Lang::Py => {
                if matches!(word, "import" | "from") {
                    it.sort = Sort::Import;
                    return it;
                }
                if word == "async" {
                    step(&mut i);
                    word = self.id(i).unwrap_or("");
                }
                if matches!(word, "def" | "class") {
                    it.is_class = word == "class";
                    it.names.extend(self.id(i + 1).map(str::to_string));
                } else {
                    let mut k = i;
                    while let Some(name) = self.id(k).filter(|_| k < end) {
                        it.names.push(name.to_string());
                        k += 1;
                        if !self.is(k, ',') {
                            break;
                        }
                        k += 1;
                    }
                    if !((self.is(k, '=') && !self.pair(k, '=', '=')) || (self.is(k, ':') && !matches!(word, "try" | "else"))) {
                        it.names.clear();
                    }
                }
            }
            Lang::Rs => {
                if word == "pub" {
                    it.exported = true;
                    step(&mut i);
                    if self.is(i, '(') {
                        i = (i + 1..end).find(|k| self.is(*k, ')') && self.toks[*k].depth == self.toks[i].depth).map_or(end, |k| k + 1);
                    }
                    word = self.id(i).unwrap_or("");
                }
                if word == "use" {
                    it.sort = Sort::Import;
                    return it;
                }
                while matches!(word, "unsafe" | "async" | "extern" | "default") || (word == "const" && matches!(self.id(i + 1), Some("fn" | "unsafe" | "async"))) {
                    step(&mut i);
                    if matches!(self.toks.get(i).map(|t| t.kind), Some(Kind::Str(_))) {
                        step(&mut i);
                    }
                    word = self.id(i).unwrap_or("");
                }
                match word {
                    "fn" | "struct" | "enum" | "union" | "trait" | "type" | "static" | "const" | "mod" => {
                        it.is_class = !matches!(word, "fn" | "static" | "const" | "mod");
                        let at = if self.id(i + 1) == Some("mut") { i + 2 } else { i + 1 };
                        it.names.extend(self.id(at).filter(|n| *n != "_").map(str::to_string));
                    }
                    "macro_rules" => it.names.extend(self.id(i + 2).map(str::to_string)),
                    "impl" => {
                        let body = (i..end).find(|k| self.is(*k, '{')).unwrap_or(end);
                        let stop = (i..body).find(|k| self.id(*k) == Some("where")).unwrap_or(body);
                        let from = (i..stop).find(|k| self.id(*k) == Some("for") && !self.is(k + 1, '<'));
                        let mut angle = 0;
                        for k in from.unwrap_or(i) + 1..stop {
                            match self.toks[k].kind {
                                Kind::Punct('<') => angle += 1,
                                Kind::Punct('>') => angle -= 1,
                                Kind::Id if angle == 0 => it.owner = Some(self.text(&self.toks[k]).to_string()),
                                _ => {}
                            }
                        }
                        it.sort = Sort::Decl;
                    }
                    _ => {}
                }
            }
        }
        if !it.names.is_empty() {
            it.sort = Sort::Decl;
        }
        it
    }

    /// Nombres de `const a = 1, { b, c: d } = x`.
    fn declarators(&self, kw: usize, end: usize) -> Vec<String> {
        let depth = self.toks[kw].depth;
        let mut out = Vec::new();
        let mut k = kw + 1;
        loop {
            if let Some(name) = self.id(k).filter(|_| k < end) {
                let after = self.next(k).filter(|n| *n < end);
                if after.is_none_or(|n| matches!(self.toks[n].kind, Kind::Punct('=' | ':' | ',' | ';' | '!')) || self.toks[n].kind == Kind::Id) {
                    out.push(name.to_string());
                }
            } else if self.is(k, '{') || self.is(k, '[') {
                let close = (k + 1..end).find(|j| self.toks[*j].depth == depth).unwrap_or(end);
                let mut value = false;
                for j in k + 1..close {
                    match self.toks[j].kind {
                        Kind::Punct('=') => value = true,
                        Kind::Punct(',') => value = false,
                        Kind::Id if !value && !self.next(j).is_some_and(|n| self.is(n, ':')) => out.push(self.text(&self.toks[j]).to_string()),
                        _ => {}
                    }
                }
            }
            let mut angle = 0i32;
            let comma = (k..end).find(|j| {
                if self.toks[*j].depth == depth {
                    match self.toks[*j].kind {
                        Kind::Punct('<') => angle += 1,
                        Kind::Punct('>') if *j == 0 || !self.pair(*j - 1, '=', '>') => angle -= 1,
                        _ => {}
                    }
                }
                self.is(*j, ',') && self.toks[*j].depth == depth && angle <= 0
            });
            match comma {
                Some(c) => k = c + 1,
                None => return out,
            }
        }
    }

    // -----------------------------------------------------------------------------------------
    // Cambio de nombre
    // -----------------------------------------------------------------------------------------

    /// La llave que contiene esta pieza es el cuerpo de una clase o interfaz.
    fn in_class_body(&self, i: usize) -> bool {
        let Some(o) = self.toks[i].open.filter(|o| self.is(*o, '{')) else { return false };
        let mut k = o;
        while let Some(p) = self.prev(k) {
            if self.toks[p].depth == self.toks[o].depth && matches!(self.toks[p].kind, Kind::Punct(';' | '}' | '{')) {
                return false;
            }
            if self.toks[p].depth < self.toks[o].depth {
                return false;
            }
            if matches!(self.id(p), Some("class" | "interface")) && self.toks[p].depth == self.toks[o].depth {
                return true;
            }
            k = p;
        }
        false
    }

    /// Qué hacer con esta aparición de un nombre: `Ok(None)` no es él, `Ok(Some(true))` hay que conservar
    /// la clave (`{ BASE }` → `{ BASE: BASE_X }`), `Err` no se sabe.
    fn occurrence(&self, i: usize, top: &Item) -> Result<Option<bool>, ()> {
        let (p, n) = (self.prev(i), self.next(i));
        let prev = |c: char| p.is_some_and(|p| self.is(p, c));
        let next = |c: char| n.is_some_and(|n| self.is(n, c));
        let assigned = next('=') && !n.is_some_and(|n| self.pair(n, '=', '=') || self.pair(n, '=', '>'));
        let in_open = |c: char| self.toks[i].open.is_some_and(|o| self.is(o, c));
        let line_first = p.is_none_or(|p| self.src[self.toks[p].b..self.toks[i].a].contains('\n'));
        if prev('.') {
            let range = p.is_some_and(|p| p > 0 && self.pair(p - 1, '.', '.'));
            return Ok(range.then_some(false));
        }
        match self.lang {
            Lang::Js => {
                if prev('#') {
                    return Ok(None);
                }
                if !in_open('{') {
                    return Ok(Some(false));
                }
                let modifier = p.and_then(|p| self.id(p)).is_some_and(|w| matches!(w, "static" | "async" | "get" | "set" | "readonly" | "public" | "private" | "protected"));
                let member = prev('{') || prev(',') || prev(';') || prev('}') || prev('*') || modifier || line_first;
                if self.in_class_body(i) {
                    return if member { Ok(None) } else { Ok(Some(false)) };
                }
                let open = self.toks[i].open.unwrap();
                if matches!(self.prev(open).and_then(|k| self.id(k)), Some("export" | "import")) {
                    return Err(());
                }
                if member && !prev('?') && (next(':') || (next('?') && n.and_then(|n| self.next(n)).is_some_and(|k| self.is(k, ':')))) {
                    return Ok(None);
                }
                if (prev('{') || prev(',')) && (next(',') || next('}') || assigned) {
                    // `let a, BASE, c;` dentro de un bloque no es un objeto
                    let from = (open + 1..i).rev().find(|k| self.is(*k, ';') && self.toks[*k].open == Some(open)).map_or(open + 1, |k| k + 1);
                    let declares = (from..i).any(|k| self.toks[k].open == Some(open) && matches!(self.id(k), Some("let" | "const" | "var")));
                    return match (declares, assigned && prev('{')) {
                        (true, _) => Ok(Some(false)),
                        (_, true) => Err(()),
                        _ => Ok(Some(true)),
                    };
                }
                if member && next('(') {
                    let open = n.unwrap();
                    let close = (open + 1..self.toks.len()).find(|k| self.is(*k, ')') && self.toks[*k].depth == self.toks[open].depth);
                    if close.and_then(|c| self.next(c)).is_some_and(|k| self.is(k, '{')) {
                        return Ok(None);
                    }
                }
                Ok(Some(false))
            }
            Lang::Py => {
                let word_before = p.and_then(|p| self.id(p)).unwrap_or("");
                if in_open('(') {
                    let o = self.toks[i].open.unwrap();
                    let params = o >= 2 && self.id(o - 2) == Some("def");
                    if params {
                        return Err(());
                    }
                    if assigned {
                        return Ok(None);
                    }
                }
                let indented = self.toks[i].a > 0 && !line_first || self.src[..self.toks[i].a].ends_with([' ', '\t']);
                let nested_def = matches!(word_before, "def" | "class") && p.is_some_and(|p| self.src[..self.toks[p].a].ends_with([' ', '\t']) && self.toks[p].a > top.a && !matches!(self.prev(p).and_then(|k| self.id(k)), Some("async")));
                if nested_def || (line_first && indented && (assigned || next(':'))) {
                    return Err(());
                }
                Ok(Some(false))
            }
            Lang::Rs => {
                if p.is_some_and(|p| p > 0 && self.pair(p - 1, ':', ':')) {
                    let head = p.and_then(|p| self.prev(p - 1)).and_then(|k| self.id(k));
                    return Ok((head == Some("self")).then_some(false));
                }
                if next('!') && !n.is_some_and(|n| self.pair(n, '!', '=')) {
                    return Err(());
                }
                if in_open('{') {
                    if next(':') && !n.is_some_and(|n| self.pair(n, ':', ':')) {
                        return Ok(None);
                    }
                    if (prev('{') || prev(',')) && (next(',') || next('}')) {
                        return Err(());
                    }
                }
                let method = p.and_then(|p| self.id(p)) == Some("fn") && self.toks[i].depth > 0;
                if method && (top.owner.is_some() || top.is_class) {
                    return Ok(None);
                }
                Ok(Some(false))
            }
        }
    }

    /// Cambia nombres solo en los elementos elegidos. `Err` dice dónde no se puede saber si es el mismo.
    fn rename(&self, picked: &BTreeSet<usize>, map: &BTreeMap<String, String>) -> Result<Unit, String> {
        let mut out = String::with_capacity(self.src.len() + 256);
        let mut from = 0;
        let doubt = |t: &Tok, name: &str| {
            format!("`{}` en la línea {} de {}: no puedo asegurar que sea el mismo nombre", name, self.src[..t.a].matches('\n').count() + 1, self.path.display())
        };
        for it in picked.iter().map(|k| &self.items[*k]) {
            if it.sort == Sort::Import {
                continue;
            }
            for i in self.range(it) {
                let t = &self.toks[i];
                if t.kind == Kind::Str(true) {
                    let text = self.text(t);
                    if let Some(name) = text.split(|c| !is_word(c)).find(|w| map.contains_key(*w)) {
                        // En un texto normal da igual; solo importa si va entre llaves
                        if text.contains('{') {
                            return Err(doubt(t, name));
                        }
                    }
                }
                let Some(new) = Some(t).filter(|t| t.kind == Kind::Id).and_then(|t| map.get(self.text(t))) else { continue };
                match self.occurrence(i, it) {
                    Ok(None) => continue,
                    Ok(Some(keep_key)) => {
                        out.push_str(&self.src[from..t.a]);
                        if keep_key {
                            out.push_str(&format!("{}: ", self.text(t)));
                        }
                        out.push_str(new);
                        from = t.b;
                    }
                    Err(()) => return Err(doubt(t, self.text(t))),
                }
            }
        }
        out.push_str(&self.src[from..]);
        Unit::new(self.lang, &self.path, &out)
    }
}

// ---------------------------------------------------------------------------------------------
// Importaciones
// ---------------------------------------------------------------------------------------------

/// Un nombre importado: cómo se llama aquí y de dónde viene.
#[derive(Debug, Clone, PartialEq)]
struct Bind {
    local: String,
    module: String,
    /// Nombre en origen; `default`, `*` o vacío (Python: `import modulo`).
    name: String,
    /// `type` de TypeScript o lo que precede a `use` en Rust.
    prefix: String,
}

#[derive(Debug, Clone)]
enum Import {
    Binds(Vec<Bind>),
    /// Sin nombres que comparar (`import './estilos.css'`, `from x import *`).
    Plain(String),
}

impl Bind {
    /// De dónde sale, con la ruta relativa resuelta desde `dir`. Dos iguales son la misma importación.
    fn origin(&self, lang: Lang, dir: &Path) -> String {
        if lang == Lang::Py && self.name.is_empty() && self.module.split('.').next() == Some(self.local.as_str()) {
            // `import os` e `import os.path` dejan el mismo `os`
            return format!("import {}", self.local);
        }
        let relative = lang == Lang::Js && self.module.starts_with('.');
        let module = if relative { tidy(&dir.join(&self.module)).to_string_lossy().into_owned() } else { self.module.clone() };
        format!("{}{}#{}", self.prefix, module, self.name)
    }

    fn key(&self, lang: Lang, dir: &Path) -> String {
        format!("{} {} {}", self.origin(lang, dir), self.module, self.local)
    }
}

fn strip_comments(u: &Unit, it: &Item) -> String {
    let mut out = String::new();
    let mut from = it.a;
    for t in u.toks[u.range(it)].iter().filter(|t| t.kind == Kind::Comment) {
        out.push_str(&u.src[from..t.a]);
        from = t.b;
    }
    out.push_str(&u.src[from..it.b]);
    out.trim().trim_end_matches(';').to_string()
}

fn parse_import(u: &Unit, it: &Item) -> Import {
    let text = strip_comments(u, it);
    let alias = |s: &str| -> (String, String) {
        let mut parts = s.split_whitespace();
        let name = parts.next().unwrap_or("").to_string();
        let local = parts.nth(1).unwrap_or(&name).to_string();
        (name, local)
    };
    match u.lang {
        Lang::Js => {
            static R: OnceLock<Regex> = OnceLock::new();
            let re = R.get_or_init(|| Regex::new(r#"(?s)^import\s+(type\s+)?([^'"]+?)\s*from\s*['"]([^'"]+)['"]\s*$"#).unwrap());
            let Some(c) = re.captures(&text) else { return Import::Plain(format!("{};", text)) };
            let (prefix, clause, module) = (c.get(1).map_or("", |_| "type "), &c[2], c[3].to_string());
            let bind = |local: &str, name: &str, prefix: &str| Bind { local: local.into(), module: module.clone(), name: name.into(), prefix: prefix.into() };
            let mut binds = Vec::new();
            let (outer, inner) = match clause.split_once('{') {
                Some((o, rest)) => (o, rest.split('}').next().unwrap_or("")),
                None => (clause, ""),
            };
            for part in outer.split(',').map(str::trim).filter(|p| !p.is_empty()) {
                match part.strip_prefix('*') {
                    Some(ns) => binds.push(bind(alias(&format!("* {}", ns)).1.as_str(), "*", prefix)),
                    None => binds.push(bind(part, "default", prefix)),
                }
            }
            for part in inner.split(',').map(str::trim).filter(|p| !p.is_empty()) {
                let (own, part) = part.strip_prefix("type ").map_or((prefix, part), |p| ("type ", p));
                let (name, local) = alias(part);
                binds.push(bind(&local, &name, own));
            }
            Import::Binds(binds)
        }
        Lang::Py => {
            let flat = text.replace(['(', ')', '\\', '\n'], " ");
            if let Some(rest) = flat.strip_prefix("from ") {
                let Some((module, names)) = rest.split_once(" import ") else { return Import::Plain(text) };
                if names.trim() == "*" || module.trim() == "__future__" {
                    return Import::Plain(text);
                }
                let names = names.split(',').map(str::trim).filter(|n| !n.is_empty()).map(alias);
                return Import::Binds(names.map(|(name, local)| Bind { local, module: module.trim().into(), name, prefix: String::new() }).collect());
            }
            let names = flat.trim_start_matches("import ").split(',').map(str::trim).filter(|n| !n.is_empty()).map(alias);
            Import::Binds(
                names
                    .map(|(module, local)| {
                        // `import a.b` deja disponible `a`
                        let local = if local == module { module.split('.').next().unwrap_or("").to_string() } else { local };
                        Bind { local, module, name: String::new(), prefix: String::new() }
                    })
                    .collect(),
            )
        }
        Lang::Rs => {
            let at = u.range(it).find(|k| u.id(*k) == Some("use")).map_or(it.a, |k| u.toks[k].a);
            let (prefix, tree) = (u.src[it.a..at].trim().to_string(), text.split_once("use ").map_or("", |x| x.1));
            let mut flat = Vec::new();
            flatten_use("", tree, &mut flat);
            let prefix = if prefix.is_empty() || prefix.starts_with("//") { String::new() } else { format!("{} ", prefix) };
            Import::Binds(
                flat.into_iter()
                    .map(|(path, local)| {
                        let (module, name) = path.rsplit_once("::").unwrap_or(("", &path));
                        // Dos `use a::*` no chocan: cada uno es su propia entrada
                        let local = if name == "*" || local == "_" { format!("{}::*", module) } else { local };
                        Bind { local, module: module.into(), name: name.into(), prefix: prefix.clone() }
                    })
                    .collect(),
            )
        }
    }
}

fn flatten_use(base: &str, tree: &str, out: &mut Vec<(String, String)>) {
    let tree = tree.trim();
    if let Some((head, rest)) = tree.split_once('{') {
        let inner = rest.trim_end().trim_end_matches('}');
        let inner = if rest.matches('}').count() > inner.matches('}').count() + 1 { &rest[..rest.rfind('}').unwrap_or(rest.len())] } else { inner };
        let (mut depth, mut from) = (0, 0);
        for (i, c) in inner.char_indices().chain([(inner.len(), ',')]) {
            match c {
                '{' => depth += 1,
                '}' => depth -= 1,
                ',' if depth == 0 => {
                    if !inner[from..i].trim().is_empty() {
                        flatten_use(&format!("{}{}", base, head.trim()), &inner[from..i], out);
                    }
                    from = i + 1;
                }
                _ => {}
            }
        }
        return;
    }
    let (path, alias) = match tree.split_once(" as ") {
        Some((p, a)) => (p.trim(), Some(a.trim().to_string())),
        None => (tree, None),
    };
    let full = if path == "self" { base.trim_end_matches("::").to_string() } else { format!("{}{}", base, path) };
    let local = alias.unwrap_or_else(|| full.rsplit("::").next().unwrap_or("").to_string());
    out.push((full, local));
}

fn render_imports(lang: Lang, binds: &[Bind]) -> Vec<String> {
    let mut out = Vec::new();
    let mut done: Vec<(&str, &str)> = Vec::new();
    for b in binds {
        let short = |b: &Bind, sep: &str| if b.name == b.local { b.name.clone() } else { format!("{}{}{}", b.name, sep, b.local) };
        match lang {
            Lang::Rs => {
                let path = if b.module.is_empty() { b.name.clone() } else { format!("{}::{}", b.module, b.name) };
                let alias = if b.name == "*" || b.local == b.name || b.local.ends_with("::*") { String::new() } else { format!(" as {}", b.local) };
                out.push(format!("{}use {}{};", b.prefix, path, alias));
            }
            Lang::Py if b.name.is_empty() => {
                let plain = b.module.split('.').next() == Some(b.local.as_str());
                out.push(if plain { format!("import {}", b.module) } else { format!("import {} as {}", b.module, b.local) });
            }
            _ if done.contains(&(&b.module, &b.prefix)) => {}
            _ => {
                done.push((&b.module, &b.prefix));
                let same: Vec<&Bind> = binds.iter().filter(|x| x.module == b.module && x.prefix == b.prefix && !x.name.is_empty()).collect();
                if lang == Lang::Py {
                    out.push(format!("from {} import {}", b.module, same.iter().map(|b| short(b, " as ")).collect::<Vec<_>>().join(", ")));
                    continue;
                }
                let named: Vec<String> = same.iter().filter(|b| !matches!(b.name.as_str(), "default" | "*")).map(|b| short(b, " as ")).collect();
                let whole: Vec<String> = same.iter().filter(|b| b.name == "*").map(|b| format!("* as {}", b.local)).collect();
                let mut lead: Vec<String> = same.iter().filter(|b| b.name == "default").map(|b| b.local.clone()).collect();
                let mut line = |clause: String| out.push(format!("import {}{} from '{}';", b.prefix, clause, b.module));
                whole.into_iter().for_each(&mut line);
                if !named.is_empty() {
                    let braces = format!("{{ {} }}", named.join(", "));
                    let first = if lead.is_empty() { braces } else { format!("{}, {}", lead.remove(0), braces) };
                    line(first);
                }
                lead.into_iter().for_each(&mut line);
            }
        }
    }
    out
}

fn tidy(p: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for c in p.components() {
        match c {
            Component::CurDir => {}
            Component::ParentDir if matches!(out.components().next_back(), Some(Component::Normal(_))) => drop(out.pop()),
            c => out.push(c),
        }
    }
    out
}

/// La misma ruta relativa (`./util.js`) vista desde la carpeta de destino.
fn rebase(spec: &str, from: &Path, to: &Path) -> String {
    let target = tidy(&from.join(spec));
    let (a, b): (Vec<_>, Vec<_>) = (target.components().collect(), to.components().collect());
    let common = a.iter().zip(&b).take_while(|(x, y)| x == y).count();
    let mut parts = vec!["..".to_string(); b.len() - common];
    parts.extend(a[common..].iter().map(|c| c.as_os_str().to_string_lossy().into_owned()));
    let path = parts.join("/");
    if path.starts_with("..") { path } else { format!("./{}", path) }
}

// ---------------------------------------------------------------------------------------------
// Unión
// ---------------------------------------------------------------------------------------------

/// Qué copiar de un archivo.
#[derive(Debug, Clone, PartialEq)]
pub enum Pick {
    All,
    Names(Vec<String>),
    Lines(usize, usize),
}

pub struct Source {
    pub path: PathBuf,
    /// Como lo nombró el modelo, para hablarle de él.
    pub label: String,
    pub content: String,
    pub pick: Pick,
}

pub struct Request<'a> {
    pub dest: &'a Path,
    pub existing: Option<&'a str>,
    pub sources: Vec<Source>,
    /// Cambiar de nombre lo que choque, si es privado de su archivo.
    pub auto_rename: bool,
    /// (archivo, nombre, nombre nuevo) elegidos por el modelo.
    pub renames: Vec<(String, String, String)>,
}

#[derive(Debug, Default)]
pub struct Merged {
    pub text: String,
    pub notes: Vec<String>,
    pub copied: usize,
    /// Qué ofrece y de qué depende el archivo resultante, leído del propio resultado.
    pub summary: String,
}

fn is_code(path: &str) -> bool {
    static R: OnceLock<Regex> = OnceLock::new();
    R.get_or_init(|| Regex::new(r"(?i)\.(js|mjs|cjs|jsx|ts|mts|cts|tsx|py|rs|go|java|kt|cs|c|h|cpp|hpp|php|rb|swift|css|scss|sql)$").unwrap()).is_match(path)
}

/// La petición es juntar o repartir código que ya existe: la llamada a `copy_code` que lo hace. Un modelo
/// pequeño rara vez la descubre solo entre tantas herramientas.
pub fn hint(workspace: &Path, text: &str) -> Option<String> {
    static VERB: OnceLock<Regex> = OnceLock::new();
    static PATH: OnceLock<Regex> = OnceLock::new();
    let verb = VERB.get_or_init(|| {
        Regex::new(r"(?i)\b(un(e|ir|irlos|irlas|ifica\w*)|fusion\w*|junt(a|ar|alos|alas|arlos)|combin(a|ar|e|es|ing)|consolid\w*|agrup\w*|muev\w*|mover\w*|extra(e|er|elos)|separ(a|ar|alos)|divid\w*|merge|join|move|split|extract|export(e|en|ar|a) las)\b").unwrap()
    });
    if !verb.is_match(text) {
        return None;
    }
    let path = PATH.get_or_init(|| Regex::new(r"[\p{L}\p{N}_.\-*]*[/\\][\p{L}\p{N}_./\\\-*]*|[\p{L}\p{N}_\-]+\.\w{1,4}\b").unwrap());
    let (mut from, mut dest): (Vec<String>, Option<String>) = (Vec::new(), None);
    for m in path.find_iter(text) {
        let p = m.as_str().replace('\\', "/");
        let p = p.trim_end_matches(['.', '/']).trim_start_matches("./").to_string();
        let real = workspace.join(&p);
        let found = if p.is_empty() || p.starts_with('/') {
            None
        } else if real.is_dir() {
            let mut exts: BTreeMap<String, usize> = BTreeMap::new();
            for f in std::fs::read_dir(&real).ok()?.flatten().filter(|f| f.path().is_file()) {
                let name = f.file_name().to_string_lossy().into_owned();
                if is_code(&name) {
                    *exts.entry(name.rsplit('.').next().unwrap_or("").to_string()).or_default() += 1;
                }
            }
            exts.into_iter().filter(|(_, n)| *n > 1).max_by_key(|(_, n)| *n).map(|(e, _)| format!("{}/*.{}", p, e))
        } else {
            Some(p).filter(|p| is_code(p))
        };
        match found {
            Some(p) if real.exists() || p.contains('*') => {
                if !from.contains(&p) {
                    from.push(p);
                }
            }
            Some(p) => dest = dest.or(Some(p)),
            None => {}
        }
    }
    // Un archivo suelto dentro de una carpeta ya incluida sobra
    let globs: Vec<String> = from.iter().filter_map(|p| p.split_once('*').map(|x| x.0.to_string())).collect();
    from.retain(|p| p.contains('*') || !globs.iter().any(|g| p.starts_with(g)));
    let several = from.len() > 1 || !globs.is_empty();
    if from.is_empty() || !(several || dest.is_some()) {
        return None;
    }
    let mut call = serde_json::json!({ "path": dest.unwrap_or_else(|| "ARCHIVO_NUEVO".into()), "from": from });
    if several {
        call["on_conflict"] = "rename".into();
    }
    Some(format!(
        "[CONSEJO DEL PROGRAMA]: ese código ya existe. Para juntarlo, repartirlo o moverlo no lo leas, no lo encargues y no lo reescribas: llama a `copy_code` con {} (para una sola parte, \"archivo#Nombre\"). Lo copia exacto en segundos y da un nombre propio a lo privado que choque. Después comprueba el resultado y ajusta lo que falte con `apply_diff`.",
        call
    ))
}

/// Archivos de `known` cuyo código se está volviendo a teclear en `content`, si es la mayor parte.
pub fn retyped(content: &str, target: &Path, known: &[PathBuf]) -> Option<Vec<PathBuf>> {
    const MIN_LINES: usize = 40;
    let useful = |l: &str| l.trim().chars().count() >= 12;
    let lines: Vec<&str> = content.lines().filter(|l| useful(l)).map(str::trim).collect();
    if lines.len() < MIN_LINES || !is_code(&target.to_string_lossy()) {
        return None;
    }
    let mut hits = vec![false; lines.len()];
    let mut from = Vec::new();
    for f in known.iter().rev().filter(|f| f.extension() == target.extension() && f.as_path() != target).take(40) {
        let Ok(t) = std::fs::read_to_string(f) else { continue };
        let theirs: HashSet<&str> = t.lines().filter(|l| useful(l)).map(str::trim).collect();
        let mut n = 0;
        for i in (0..lines.len()).filter(|i| theirs.contains(lines[*i])) {
            n += usize::from(!hits[i]);
            hits[i] = true;
        }
        if n >= 5 {
            from.push(f.clone());
        }
    }
    from.reverse();
    (!from.is_empty() && hits.iter().filter(|h| **h).count() * 2 >= lines.len()).then_some(from)
}

/// `archivo`, `archivo#Nombre,otro` o `archivo#L10-40`.
pub fn parse_pick(raw: &str) -> Result<(String, Pick), String> {
    static R: OnceLock<Regex> = OnceLock::new();
    let re = R.get_or_init(|| Regex::new(r"^[Ll](\d+)(?:\s*-\s*[Ll]?(\d+))?$").unwrap());
    let raw = raw.trim();
    let Some((path, what)) = raw.split_once('#') else { return Ok((raw.to_string(), Pick::All)) };
    let what = what.trim();
    if let Some(c) = re.captures(what) {
        let a: usize = c[1].parse().unwrap_or(0);
        let b: usize = c.get(2).map_or(a, |m| m.as_str().parse().unwrap_or(0));
        if a == 0 || b < a {
            return Err(format!("[ERROR copy_code]: el rango de «{}» no es válido.", raw));
        }
        return Ok((path.trim().into(), Pick::Lines(a, b)));
    }
    let names: Vec<String> = what.split(',').map(|n| n.trim().to_string()).filter(|n| !n.is_empty()).collect();
    if names.is_empty() {
        return Ok((path.trim().into(), Pick::All));
    }
    Ok((path.trim().into(), Pick::Names(names)))
}

fn new_name(lang: Lang, name: &str, is_class: bool, stem: &str) -> String {
    let parts: Vec<String> = stem.split(|c: char| !c.is_alphanumeric()).filter(|p| !p.is_empty()).map(str::to_string).collect();
    let camel: String = parts.iter().map(|p| p[..p.chars().next().unwrap().len_utf8()].to_uppercase() + &p[p.chars().next().unwrap().len_utf8()..]).collect();
    if !name.chars().any(char::is_lowercase) {
        format!("{}_{}", name, parts.join("_").to_uppercase())
    } else if lang == Lang::Js || is_class {
        format!("{}{}", name, camel)
    } else {
        format!("{}_{}", name, parts.join("_").to_lowercase())
    }
}

struct Part {
    unit: Unit,
    label: String,
    picked: BTreeSet<usize>,
    whole: bool,
}

impl Part {
    /// Elige los elementos pedidos y lo que necesitan de su propio archivo.
    fn new(unit: Unit, label: String, pick: &Pick, notes: &mut Vec<String>) -> Result<Self, String> {
        let mut picked = BTreeSet::new();
        let Pick::Names(names) = pick else {
            picked.extend(0..unit.items.len());
            return Ok(Part { unit, label, picked, whole: true });
        };
        let having = |n: &str| -> Vec<usize> {
            let mine = |it: &Item| it.sort == Sort::Decl && (it.names.iter().any(|x| x == n) || it.owner.as_deref() == Some(n));
            (0..unit.items.len()).filter(|k| mine(&unit.items[*k])).collect()
        };
        for n in names {
            let mut found = having(n);
            if found.is_empty() {
                // `alertas` por `Alertas`: vale si solo hay un nombre así
                let alike: BTreeSet<&String> =
                    unit.items.iter().filter(|i| i.sort == Sort::Decl).flat_map(|i| &i.names).filter(|x| x.to_lowercase() == n.to_lowercase()).collect();
                if let (1, Some(x)) = (alike.len(), alike.first()) {
                    notes.push(format!("En {} el nombre es `{}`, no `{}`.", label, x, n));
                    found = having(x);
                }
            }
            if found.is_empty() {
                let all: Vec<&str> = unit.items.iter().filter(|i| i.sort == Sort::Decl).flat_map(|i| &i.names).map(String::as_str).collect();
                return Err(format!(
                    "[ERROR copy_code]: `{}` no está declarado en el primer nivel de {}; no se escribió nada. Ahí hay: {}.",
                    n,
                    label,
                    if all.is_empty() { "nada con nombre".to_string() } else { all.join(", ") }
                ));
            }
            picked.extend(found);
        }
        let mut extra = Vec::new();
        let mut todo: Vec<usize> = picked.iter().copied().collect();
        while let Some(k) = todo.pop() {
            let needs: Vec<String> = unit.uses(&unit.items[k]).into_iter().map(str::to_string).collect();
            for (j, n) in needs.iter().flat_map(|n| having(n).into_iter().map(move |j| (j, n))) {
                if picked.insert(j) {
                    todo.push(j);
                    if !extra.contains(n) {
                        extra.push(n.clone());
                    }
                }
            }
        }
        if !extra.is_empty() {
            extra.sort();
            notes.push(format!("De {} también se copió lo que necesita: {}.", label, extra.join(", ")));
        }
        // Un `use` de un trait de Rust hace falta aunque no se nombre
        let used: HashSet<&str> = picked.iter().flat_map(|k| unit.uses(&unit.items[*k])).collect();
        let imports: Vec<usize> = (0..unit.items.len())
            .filter(|k| unit.items[*k].sort == Sort::Import)
            .filter(|k| match parse_import(&unit, &unit.items[*k]) {
                Import::Binds(b) => unit.lang == Lang::Rs || b.iter().any(|b| used.contains(b.local.as_str())),
                Import::Plain(_) => unit.lang == Lang::Py,
            })
            .collect();
        picked.extend(imports);
        Ok(Part { unit, label, picked, whole: false })
    }

    fn items(&self) -> impl Iterator<Item = &Item> {
        self.picked.iter().map(|k| &self.unit.items[*k])
    }

    fn imports(&self) -> Vec<Bind> {
        let used: HashSet<&str> = self.items().filter(|i| i.sort != Sort::Import).flat_map(|i| self.unit.uses(i)).collect();
        self.items()
            .filter(|i| i.sort == Sort::Import)
            .filter_map(|i| match parse_import(&self.unit, i) {
                Import::Binds(b) => Some(b),
                Import::Plain(_) => None,
            })
            .flatten()
            .filter(|b| self.whole || self.unit.lang == Lang::Rs || used.contains(b.local.as_str()))
            .collect()
    }
}

fn excerpt(s: &str) -> String {
    let one = s.split_whitespace().collect::<Vec<_>>().join(" ");
    let cut: String = one.chars().take(90).collect();
    if cut.len() < one.len() { cut + "…" } else { cut }
}

pub fn merge(req: Request) -> Result<Merged, String> {
    let mut out = Merged::default();
    let lang = lang_of(req.dest).filter(|_| req.sources.iter().all(|s| !matches!(s.pick, Pick::Lines(..))));
    let Some(lang) = lang else { return append_raw(req) };
    let fail = |label: &str, why: String| {
        format!("[ERROR copy_code]: no pude analizar {} ({}); no se escribió nada. Copia por líneas (`archivo#L10-40`) o edítalo a mano.", label, why)
    };
    let dest = match req.existing {
        Some(t) => Some(Unit::new(lang, req.dest, t).map_err(|e| fail("el archivo de destino", e))?),
        None => None,
    };
    let mut parts = Vec::new();
    for s in &req.sources {
        if lang_of(&s.path) != Some(lang) {
            return Err(format!("[ERROR copy_code]: {} y el destino son de lenguajes distintos; no se escribió nada.", s.label));
        }
        let unit = Unit::new(lang, &s.path, &s.content).map_err(|e| fail(&s.label, e))?;
        parts.push(Part::new(unit, s.label.clone(), &s.pick, &mut out.notes)?);
    }

    // 0. Lo que ya se copió antes, aunque entonces se cambiaran sus nombres privados
    let mut known = 0;
    let mut present = Vec::new();
    for p in parts.iter_mut().filter(|p| dest.as_ref().is_some_and(|d| already_in(d, p))) {
        present.push(p.label.clone());
        known += req.renames.iter().filter(|(f, ..)| names_file(f, &p.label)).count();
        p.picked.clear();
    }
    if !present.is_empty() {
        out.notes.push(format!("Ya estaba completo en el destino y no se repitió: {}.", present.join(", ")));
    }

    // 1. Nombres que eligió el modelo
    for p in parts.iter_mut().filter(|p| !p.picked.is_empty()) {
        let map: BTreeMap<String, String> =
            req.renames.iter().filter(|(f, ..)| names_file(f, &p.label)).map(|(_, a, b)| (a.clone(), b.clone())).collect();
        known += map.len();
        if let Some(bad) = map.keys().find(|n| !p.items().any(|i| i.sort == Sort::Decl && i.names.contains(n))) {
            return Err(format!("[ERROR copy_code]: `rename` pide cambiar `{}`, que no se está copiando de {}; no se escribió nada.", bad, p.label));
        }
        apply(p, &map, &mut out.notes)?;
    }
    if known < req.renames.len() {
        return Err("[ERROR copy_code]: `rename` menciona un archivo que no está en `from`; usa la forma «archivo#Nombre=NombreNuevo». No se escribió nada.".into());
    }

    // 2. Choques entre nombres privados de cada archivo
    let clashes = private_clashes(dest.as_ref(), &parts);
    if !clashes.is_empty() && !req.auto_rename {
        return Err(explain(&clashes, true));
    }
    let words: HashSet<String> = parts.iter().flat_map(|p| p.unit.toks.iter().filter(|t| t.kind == Kind::Id).map(|t| p.unit.text(t).to_string())).collect();
    for (k, p) in parts.iter_mut().enumerate() {
        let stem = p.unit.path.file_stem().map(|s| s.to_string_lossy().into_owned()).unwrap_or_default();
        let twins = req.sources.iter().enumerate().filter(|(j, s)| *j < k && s.path.file_stem() == p.unit.path.file_stem()).count();
        let mut map = BTreeMap::new();
        for c in clashes.iter().filter(|c| c.at.iter().any(|(who, _)| *who == Some(k))) {
            let class = p.items().any(|i| i.is_class && i.names.contains(&c.name));
            let mut n = if twins > 0 { twins + 1 } else { 1 };
            let base = new_name(lang, &c.name, class, &stem);
            let mut name = if n > 1 { format!("{}{}", base, n) } else { base.clone() };
            while words.contains(&name) {
                n += 1;
                name = format!("{}{}", base, n);
            }
            map.insert(c.name.clone(), name);
        }
        apply(p, &map, &mut out.notes)?;
    }

    // 3. Lo que siga chocando es público o importado: decide el modelo
    let rest = public_clashes(dest.as_ref(), &parts);
    if !rest.is_empty() {
        return Err(explain(&rest, false));
    }
    assemble(&req, lang, dest, parts, out)
}

fn names_file(given: &str, label: &str) -> bool {
    given == label || label.ends_with(&format!("/{}", given))
}

/// Todo lo que se pide de este archivo está ya en el destino, con sus nombres o con los que da el programa.
fn already_in(dest: &Unit, p: &Part) -> bool {
    let codes: HashSet<String> = dest.items.iter().map(|i| dest.code(i)).collect();
    let names: HashSet<&String> = dest.items.iter().flat_map(|i| &i.names).collect();
    let stem = p.unit.path.file_stem().map(|s| s.to_string_lossy().into_owned()).unwrap_or_default();
    let own = p.items().filter(|i| i.sort == Sort::Decl && !i.exported);
    let map: BTreeMap<String, String> = own
        .flat_map(|i| i.names.iter().map(|n| (n.clone(), new_name(p.unit.lang, n, i.is_class, &stem))))
        .filter(|(_, new)| names.contains(new))
        .collect();
    let all_there = |u: &Unit| {
        let mut wanted = p.picked.iter().map(|k| &u.items[*k]).filter(|i| i.sort == Sort::Decl).peekable();
        wanted.peek().is_some() && wanted.all(|i| codes.contains(&u.code(i)))
    };
    all_there(&p.unit) || (!map.is_empty() && p.unit.rename(&p.picked, &map).is_ok_and(|u| all_there(&u)))
}

fn apply(p: &mut Part, map: &BTreeMap<String, String>, notes: &mut Vec<String>) -> Result<(), String> {
    if map.is_empty() {
        return Ok(());
    }
    p.unit = p.unit.rename(&p.picked, map).map_err(|e| {
        format!("[ERROR copy_code]: no se escribió nada. Al cambiar de nombre, {}. Elige otro nombre o copia ese archivo aparte y ajústalo con `apply_diff`.", e)
    })?;
    let list: Vec<String> = map.iter().map(|(a, b)| format!("{} → {}", a, b)).collect();
    notes.push(format!("En lo copiado de {} se cambió {}.", p.label, list.join(", ")));
    Ok(())
}

struct Clash {
    name: String,
    /// `None` = el archivo de destino.
    at: Vec<(Option<usize>, String)>,
}

/// Quién declara cada nombre: (parte, elemento). `None` = destino.
type Holders<'a> = BTreeMap<String, Vec<(Option<usize>, &'a Unit, &'a Item, &'a str)>>;

fn holders<'a>(dest: Option<&'a Unit>, parts: &'a [Part]) -> Holders<'a> {
    let mut out: Holders = BTreeMap::new();
    let theirs = dest.into_iter().flat_map(|u| u.items.iter().map(move |i| (None, u, i, "el destino")));
    let ours = parts.iter().enumerate().flat_map(|(k, p)| p.items().map(move |i| (Some(k), &p.unit, i, p.label.as_str())));
    for (who, u, it, label) in theirs.chain(ours).filter(|x| x.2.sort == Sort::Decl) {
        for n in &it.names {
            out.entry(n.clone()).or_default().push((who, u, it, label));
        }
    }
    out
}

fn private_clashes(dest: Option<&Unit>, parts: &[Part]) -> Vec<Clash> {
    let all = holders(dest, parts);
    let mut bad: BTreeSet<&str> = BTreeSet::new();
    let shared: Vec<_> = all.iter().filter(|(_, h)| h.iter().any(|x| x.0 != h[0].0)).collect();
    // Dos funciones con el mismo texto no son la misma si usan una constante que vale distinto
    loop {
        let before = bad.len();
        for (n, h) in &shared {
            let differs = h.iter().any(|x| x.1.code(x.2) != h[0].1.code(h[0].2));
            if differs || h.iter().any(|x| x.1.uses(x.2).iter().any(|u| *u != n.as_str() && bad.contains(u) && all[*u].iter().any(|y| y.0 == x.0))) {
                bad.insert(n);
            }
        }
        if bad.len() == before {
            break;
        }
    }
    let lang = parts.first().map(|p| p.unit.lang);
    let mine = |x: &(Option<usize>, &Unit, &Item, &str)| {
        x.0.is_some() && !x.2.exported && !x.2.names.iter().any(|n| n == "default" || n.starts_with("__")) && !(lang == Some(Lang::Py) && x.2.is_class)
    };
    bad.into_iter()
        .filter(|n| all[*n].iter().any(mine))
        .map(|n| Clash {
            name: n.to_string(),
            at: all[n].iter().filter(|x| x.0.is_none() || mine(x)).map(|x| (x.0, format!("{}: `{}`", x.3, excerpt(&x.1.code(x.2))))).collect(),
        })
        .collect()
}

fn public_clashes(dest: Option<&Unit>, parts: &[Part]) -> Vec<Clash> {
    let all = holders(dest, parts);
    let mut out: Vec<Clash> = Vec::new();
    for (n, h) in &all {
        if h.iter().any(|x| x.0 != h[0].0 && x.1.code(x.2) != h[0].1.code(h[0].2)) {
            out.push(Clash { name: n.clone(), at: h.iter().map(|x| (x.0, format!("{}: `{}`", x.3, excerpt(&x.1.code(x.2))))).collect() });
        }
    }
    let Some(lang) = parts.first().map(|p| p.unit.lang) else { return out };
    // Un nombre importado en un archivo y declarado o importado de otro sitio en otro
    let mut seen: HashMap<String, (Option<usize>, String, String)> = HashMap::new();
    let theirs = dest.into_iter().flat_map(|u| {
        u.items.iter().filter(|i| i.sort == Sort::Import).flat_map(|i| match parse_import(u, i) {
            Import::Binds(b) => b,
            Import::Plain(_) => Vec::new(),
        }).map(|b| (None, b, "el destino"))
    });
    let ours = parts.iter().enumerate().flat_map(|(k, p)| p.imports().into_iter().map(move |b| (Some(k), b, p.label.as_str())));
    for (who, b, label) in theirs.chain(ours) {
        let dir = who.map_or(dest.map(|d| &d.path), |k| Some(&parts[k].unit.path)).and_then(|p| p.parent()).unwrap_or(Path::new(""));
        let origin = b.origin(lang, dir);
        let says = format!("{}: importa `{}` de `{}`", label, b.local, b.module);
        // Un archivo que importa lo que ahora queda declarado al lado no choca
        let absorbed = |x: &&(Option<usize>, &Unit, &Item, &str)| x.0 != who && !refers_to(&b, dir, &x.1.path, x.1.lang);
        if let Some(x) = all.get(&b.local).and_then(|h| h.iter().find(absorbed)) {
            out.push(Clash { name: b.local.clone(), at: vec![(who, says.clone()), (x.0, format!("{}: `{}`", x.3, excerpt(&x.1.code(x.2))))] });
        }
        match seen.get(&b.local) {
            Some((w, o, s)) if *w != who && *o != origin => out.push(Clash { name: b.local.clone(), at: vec![(*w, s.clone()), (who, says)] }),
            Some(_) => {}
            None => drop(seen.insert(b.local.clone(), (who, origin, says))),
        }
    }
    out
}

/// El nombre importado viene de este archivo y conserva su nombre.
fn refers_to(b: &Bind, dir: &Path, file: &Path, lang: Lang) -> bool {
    if b.name != b.local {
        return false;
    }
    match lang {
        Lang::Js => b.module.starts_with('.') && tidy(&dir.join(&b.module)).with_extension("") == tidy(file).with_extension(""),
        _ => {
            let sep = if lang == Lang::Py { "." } else { "::" };
            let last = b.module.rsplit(sep).next().unwrap_or("");
            !last.is_empty() && file.file_stem().is_some_and(|s| s == last)
        }
    }
}

fn explain(clashes: &[Clash], private: bool) -> String {
    let mut t = format!("[CHOQUE DE NOMBRES]: no se escribió nada. {} nombre(s) significan cosas distintas según el archivo:\n", clashes.len());
    for c in clashes.iter().take(6) {
        t.push_str(&format!("- `{}`:\n", c.name));
        for (_, s) in c.at.iter().take(3) {
            t.push_str(&format!("    {}\n", s));
        }
        if c.at.len() > 3 {
            t.push_str(&format!("    … y {} más\n", c.at.len() - 3));
        }
    }
    if clashes.len() > 6 {
        t.push_str(&format!("- … y {} nombre(s) más\n", clashes.len() - 6));
    }
    t.push_str(if private {
        "Son privados de cada archivo. Repite la misma llamada con `on_conflict`: \"rename\" y el programa dará a cada uno un nombre propio sin cambiar lo que hace el código. Para elegirlos tú, usa `rename`."
    } else {
        "Son públicos o importados, así que decides tú: pon un nombre nuevo con `rename` (\"archivo#Nombre=NombreNuevo\") o copia solo una de las versiones (\"archivo#Nombre\")."
    });
    t
}

fn assemble(req: &Request, lang: Lang, dest: Option<Unit>, parts: Vec<Part>, mut out: Merged) -> Result<Merged, String> {
    let to = req.dest.parent().unwrap_or(Path::new(""));
    let mut codes: HashSet<String> = dest.iter().flat_map(|u| u.items.iter().map(|i| u.code(i))).collect();
    let in_dest = codes.clone();
    let mut binds: Vec<Bind> = Vec::new();
    let mut have: HashSet<String> = HashSet::new();
    let mut imports: Vec<String> = Vec::new();
    for it in dest.iter().flat_map(|u| u.items.iter().filter(|i| i.sort == Sort::Import).map(move |i| parse_import(u, i))) {
        match it {
            Import::Binds(b) => have.extend(b.into_iter().map(|b| b.key(lang, to))),
            Import::Plain(t) => drop(have.insert(t)),
        }
    }
    let declared: HashSet<String> = holders(dest.as_ref(), &parts).into_keys().collect();
    let (mut head, mut body): (Vec<String>, String) = (Vec::new(), String::new());
    let (mut skipped, mut loose) = (0, Vec::new());
    let mut common_exports = 0;
    for p in &parts {
        let from = p.unit.path.parent().unwrap_or(Path::new(""));
        for b in p.imports() {
            let mut b = b;
            let absorbed = parts.iter().map(|q| q.unit.path.as_path()).chain([req.dest]).any(|f| refers_to(&b, from, f, lang));
            if absorbed && declared.contains(&b.local) {
                continue;
            }
            if lang == Lang::Js && b.module.starts_with('.') {
                b.module = rebase(&b.module, from, to);
            } else if from != to && (b.module.starts_with('.') || b.module.starts_with("super")) {
                out.notes.push(format!("Revisa `{}` importado de `{}`: la ruta es relativa a {}.", b.local, b.module, p.label));
            }
            if have.insert(b.key(lang, to)) {
                binds.push(b);
            }
        }
        for it in p.items().filter(|i| i.sort == Sort::Import) {
            if let Import::Plain(t) = parse_import(&p.unit, it) {
                let t = relocate(lang, &t, from, to);
                if have.insert(t.clone()) {
                    imports.push(t);
                }
            }
        }
        let mut last: Option<&Item> = None;
        for (n, it) in p.items().filter(|i| i.sort != Sort::Import).enumerate() {
            let code = p.unit.code(it);
            let mut text = relocate(lang, &p.unit.src[it.a..it.b], from, to);
            if lang == Lang::Rs && n == 0 {
                // `//!` documenta el archivo entero: solo vale al principio
                let doc: Vec<&str> = text.lines().take_while(|l| l.starts_with("//")).collect();
                if doc.first().is_some_and(|l| l.starts_with("//!")) {
                    let (inner, rest): (Vec<&str>, Vec<&str>) = doc.iter().partition(|l| l.starts_with("//!"));
                    if dest.is_none() && head.is_empty() {
                        head.push(inner.join("\n"));
                    }
                    let after = text.lines().skip(doc.len());
                    text = rest.into_iter().chain(after).collect::<Vec<_>>().join("\n").trim_start_matches('\n').to_string();
                }
            }
            let directive = it.sort == Sort::Loose
                && ((lang == Lang::Rs && code.starts_with("# !")) || (lang != Lang::Rs && n == 0 && p.unit.toks[p.unit.range(it)].iter().all(|t| matches!(t.kind, Kind::Str(_) | Kind::Comment | Kind::Punct(';')))));
            if directive {
                // Una docstring o un `'use strict'` solo tienen sentido al principio
                if dest.is_none() && codes.insert(code) && (head.is_empty() || lang == Lang::Rs) {
                    head.push(text);
                }
                continue;
            }
            if it.sort == Sort::Loose {
                if in_dest.contains(&code) {
                    continue;
                }
                common_exports += usize::from(code.starts_with("module . exports ="));
                loose.push(format!("{}: `{}`", p.label, excerpt(&code)));
            } else if !codes.insert(code) {
                skipped += 1;
                continue;
            }
            // Lo que iba junto en el original sigue junto
            let gap = last.map(|l| &p.unit.src[l.b..it.a]).filter(|g| g.trim().is_empty() && g.contains('\n'));
            if !body.is_empty() {
                body.push_str(gap.unwrap_or("\n\n"));
            }
            body.push_str(&text);
            last = Some(it);
            out.copied += 1;
        }
    }
    common_exports += usize::from(common_exports > 0 && in_dest.iter().any(|c| c.starts_with("module . exports =")));
    if common_exports > 1 {
        return Err("[ERROR copy_code]: varios archivos asignan `module.exports` y la última asignación anularía a las demás; no se escribió nada. Copia por nombre (`archivo#Nombre`) y escribe tú un solo `module.exports` al final.".into());
    }
    if skipped > 0 {
        out.notes.push(format!("{} elemento(s) ya estaban, idénticos, y no se repitieron.", skipped));
    }
    if !loose.is_empty() {
        out.notes.push(format!("Hay instrucciones sueltas, que se ejecutan al cargar el archivo; revisa si las quieres: {}.", loose.iter().take(4).cloned().collect::<Vec<_>>().join("; ")));
    }
    imports.sort_by_key(|t| !t.contains("__future__"));
    imports.extend(render_imports(lang, &binds));
    let imports = imports.join("\n");
    let blocks = |v: &[&str]| v.iter().filter(|s| !s.trim().is_empty()).map(|s| s.trim_matches('\n')).collect::<Vec<_>>().join("\n\n");
    out.text = match &dest {
        None => blocks(&[&head.join("\n"), &imports, &body]) + "\n",
        Some(u) => {
            let last = u.items.iter().rfind(|i| i.sort == Sort::Import);
            let lead = u.items.iter().take_while(|i| i.sort == Sort::Loose && u.toks[u.range(i)].iter().all(|t| !matches!(t.kind, Kind::Id))).last();
            let at = last.or(lead).map_or_else(|| u.items.first().map_or(0, |i| i.a), |i| i.b);
            let (top, bottom) = u.src.split_at(at);
            let joined = match (imports.is_empty(), last.is_some()) {
                (true, _) => u.src.clone(),
                (_, true) => format!("{}\n{}{}", top, imports, bottom),
                _ => format!("{}\n", blocks(&[top, &imports, bottom])),
            };
            if body.is_empty() { joined } else { format!("{}\n\n{}\n", joined.trim_end(), body.trim_matches('\n')) }
        }
    };
    // Lo escrito tiene que poder leerse igual de bien que lo que había
    let check = Unit::new(lang, req.dest, &out.text).map_err(|e| format!("[ERROR copy_code]: el resultado no quedaría bien ({}); no se escribió nada.", e))?;
    let public: Vec<&str> = check.items.iter().filter(|i| i.sort == Sort::Decl && (i.exported || lang == Lang::Py))
        .flat_map(|i| &i.names).map(String::as_str).filter(|n| lang != Lang::Py || !n.starts_with('_')).collect();
    let mut deps: Vec<String> = check.items.iter().filter(|i| i.sort == Sort::Import).flat_map(|i| match parse_import(&check, i) {
        Import::Binds(b) => b.into_iter().map(|b| if b.module.is_empty() { b.name } else { b.module }).collect(),
        Import::Plain(t) => vec![t],
    }).collect();
    deps.sort();
    deps.dedup();
    let list = |v: &[&str]| match v.len() {
        0 => "nada".to_string(),
        n if n > 40 => format!("{} y {} más", v[..40].join(", "), n - 40),
        _ => v.join(", "),
    };
    out.summary = format!(
        "Comprobado por el programa: {} {}; importa de: {}.",
        if lang == Lang::Py { "define" } else { "exporta" },
        list(&public),
        list(&deps.iter().map(String::as_str).collect::<Vec<_>>())
    );
    let mut names = HashSet::new();
    if lang == Lang::Js {
        let fresh: HashSet<&String> = parts.iter().flat_map(|p| p.items().flat_map(|i| &i.names)).collect();
        if let Some(n) = check.items.iter().flat_map(|i| &i.names).find(|n| !names.insert(n.as_str()) && fresh.contains(n)) {
            return Err(format!("[ERROR copy_code]: `{}` quedaría declarado dos veces; no se escribió nada.", n));
        }
    }
    Ok(out)
}

/// Ajusta las rutas relativas de `require('./x')`, `import('./x')` y `export … from './x'`.
fn relocate(lang: Lang, text: &str, from: &Path, to: &Path) -> String {
    static R: OnceLock<Regex> = OnceLock::new();
    if lang != Lang::Js || from == to {
        return text.to_string();
    }
    let re = R.get_or_init(|| Regex::new(r#"(?m)(\b(?:require|import)\(\s*['"]|^import\s*['"]|^export\s[^'"\n]*\bfrom\s*['"])(\.{1,2}/[^'"]+)"#).unwrap());
    re.replace_all(text, |c: &regex::Captures| format!("{}{}", &c[1], rebase(&c[2], from, to))).into_owned()
}

/// Copia literal, sin revisar nombres: rangos de líneas y lenguajes que no se analizan.
fn append_raw(req: Request) -> Result<Merged, String> {
    if req.auto_rename && !req.renames.is_empty() || !req.renames.is_empty() {
        return Err("[ERROR copy_code]: `rename` solo funciona copiando archivos o nombres de JavaScript, TypeScript, Python o Rust; no se escribió nada.".into());
    }
    let mut blocks: Vec<String> = req.existing.map(|t| t.trim_end().to_string()).filter(|t| !t.is_empty()).into_iter().collect();
    let mut out = Merged::default();
    for s in &req.sources {
        let block = match &s.pick {
            Pick::All => s.content.trim_end().to_string(),
            Pick::Lines(a, b) => {
                let total = s.content.lines().count();
                if *b > total {
                    return Err(format!("[ERROR copy_code]: {} tiene {} líneas y pediste hasta la {}; no se escribió nada.", s.label, total, b));
                }
                s.content.lines().skip(a - 1).take(b - a + 1).collect::<Vec<_>>().join("\n")
            }
            Pick::Names(n) => {
                return Err(format!(
                    "[ERROR copy_code]: no sé buscar `{}` por nombre en este caso; no se escribió nada. Usa líneas para todo: `archivo#L10-40`.",
                    n.join(", ")
                ))
            }
        };
        out.copied += 1;
        blocks.push(block);
    }
    out.text = blocks.join("\n\n") + "\n";
    out.notes.push("Es una copia literal: el programa no revisó si hay nombres repetidos ni importaciones que falten.".into());
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn run(dest: &str, existing: Option<&str>, files: &[(&str, &str)], auto: bool, renames: &[(&str, &str, &str)]) -> Result<Merged, String> {
        let sources = files
            .iter()
            .map(|(p, c)| {
                let (path, pick) = parse_pick(p).unwrap();
                Source { path: PathBuf::from(&path), label: path, content: c.to_string(), pick }
            })
            .collect();
        let renames = renames.iter().map(|(a, b, c)| (a.to_string(), b.to_string(), c.to_string())).collect();
        merge(Request { dest: Path::new(dest), existing, sources, auto_rename: auto, renames })
    }

    const A: &str = "// Pedidos\nconst BASE = 3;\n\nfunction ajustar(v) {\n  return v % BASE;\n}\n\nexport class Pedidos {\n  BASE = 1;\n  ajustar(x) { return ajustar(x) + this.BASE + BASE; }\n  ver(BASE2) { return { BASE, base: BASE, t: `BASE ${BASE + 1} ${'}'}` }; }\n}\n";

    #[test]
    fn classes_with_colliding_private_names_are_joined_without_changing_what_they_do() {
        let b = A.replace("Pedidos", "Clientes").replace("BASE = 3", "BASE = 7");
        let files = [("m/pedidos.js", A), ("m/clientes.js", b.as_str())];
        // Primero se explica y no se escribe
        let e = run("todo.js", None, &files, false, &[]).unwrap_err();
        assert!(e.starts_with("[CHOQUE") && e.contains("`BASE`") && e.contains("on_conflict"), "{}", e);
        // `ajustar` es idéntica en los dos, pero usa un BASE distinto: también choca
        assert!(e.contains("`ajustar`"), "{}", e);
        let m = run("todo.js", None, &files, true, &[]).unwrap();
        for s in [
            "const BASE_PEDIDOS = 3;",
            "const BASE_CLIENTES = 7;",
            "return v % BASE_CLIENTES;",
            "  BASE = 1;\n  ajustar(x) { return ajustarClientes(x) + this.BASE + BASE_CLIENTES; }",
            "ver(BASE2) { return { BASE: BASE_CLIENTES, base: BASE_CLIENTES, t: `BASE ${BASE_CLIENTES + 1} ${'}'}` }; }",
            "export class Pedidos {",
        ] {
            assert!(m.text.contains(s), "falta {}\n{}", s, m.text);
        }
        // Repetir la copia no duplica nada; añadir otro archivo respeta lo que ya había
        let again = run("todo.js", Some(&m.text), &files, true, &[]).unwrap();
        assert_eq!(again.text.matches("class Pedidos").count(), 1, "{}", again.text);
        assert_eq!((again.text.as_str(), again.copied), (m.text.as_str(), 0));
        assert_eq!(m.summary, "Comprobado por el programa: exporta Pedidos, Clientes; importa de: nada.");
        // Uno solo de los ya copiados, sin pedir nada o con otro nombre: tampoco se duplica
        for renames in [&[][..], &[("clientes.js", "Clientes", "Otra")][..]] {
            let one = run("todo.js", Some(&m.text), &files[1..], false, renames).unwrap();
            assert!(one.text == m.text && one.notes[0].contains("Ya estaba completo"), "{:?}", one.notes);
        }
        let one = run("todo.js", None, &files[..1], false, &[]).unwrap();
        assert_eq!(one.text, A);
        let two = run("todo.js", Some(&one.text), &files[1..], true, &[]).unwrap();
        assert!(two.text.starts_with(A.trim_end()) && two.text.contains("BASE_CLIENTES = 7"));
    }

    #[test]
    fn a_name_brings_what_it_needs_and_only_that() {
        let src = "import { join, sep } from 'node:path';\nimport z from './z.js';\nconst A = 1;\nconst B = A + 1;\nconst SOBRA = z;\nexport function usa() { return join('a', String(B)); }\ninit();\n";
        let m = run("otra/d.js", None, &[("src/a.js#usa", src)], false, &[]).unwrap();
        assert_eq!(m.text, "import { join } from 'node:path';\n\nconst A = 1;\nconst B = A + 1;\n\nexport function usa() { return join('a', String(B)); }\n");
        assert!(m.notes[0].contains("A, B"));
        let e = run("d.js", None, &[("src/a.js#nada", src)], false, &[]).unwrap_err();
        let m = run("src/d.js", None, &[("src/a.js#USA", src)], false, &[]).unwrap();
        assert!(m.text.contains("export function usa()") && m.notes[0].contains("`usa`, no `USA`"), "{:?}", m.notes);
        let two = "const caja = 1;\nclass Caja {}\n";
        assert!(run("d.js", None, &[("src/a.js#CAJA", two)], false, &[]).is_err(), "con dos candidatos no se elige");
        assert!(e.contains("`nada`") && e.contains("SOBRA"), "{}", e);
        // Archivo entero: rutas relativas ajustadas y aviso de lo que se ejecuta solo
        let m = run("otra/d.js", None, &[("src/a.js", src)], false, &[]).unwrap();
        assert!(m.text.contains("import z from '../src/z.js';") && m.notes.iter().any(|n| n.contains("init")), "{}", m.text);
    }

    #[test]
    fn imports_are_shared_and_files_that_import_each_other_stop_doing_it() {
        let a = "import fs, { x } from 'lib';\nimport { b } from './b.js';\nexport const a = () => b(x, fs);\n";
        let b = "import { x, y as yy } from 'lib';\nexport function b(...r) { return [r, x, yy]; }\n";
        let m = run("todo.js", None, &[("a.js", a), ("b.js", b)], false, &[]).unwrap();
        assert!(m.text.starts_with("import fs, { x, y as yy } from 'lib';\n\nexport const a"), "{}", m.text);
        // El mismo nombre importado de dos sitios lo resuelve el modelo
        let c = "import { x } from 'otra';\nexport const c = x;\n";
        let e = run("todo.js", None, &[("a.js#a", a), ("b.js", b), ("c.js", c)], true, &[]).unwrap_err();
        assert!(e.contains("`x`") && e.contains("decides tú"), "{}", e);
    }

    #[test]
    fn public_names_are_only_renamed_when_asked() {
        let (a, b) = ("export function crear() { return 1; }\n", "export function crear() { return 2; }\nexport const usa = () => crear();\n");
        let files = [("a.ts", a), ("b.ts", b)];
        assert!(run("t.ts", None, &files, true, &[]).unwrap_err().contains("archivo#Nombre=NombreNuevo"));
        let m = run("t.ts", None, &files, false, &[("b.ts", "crear", "crearB")]).unwrap();
        assert!(m.text.contains("function crearB() { return 2; }") && m.text.contains("=> crearB()"), "{}", m.text);
        assert!(run("t.ts", None, &files, false, &[("b.ts", "nada", "x")]).is_err());
        assert!(run("t.ts", None, &files, false, &[("z.ts", "crear", "x")]).is_err());
    }

    #[test]
    fn doubtful_cases_are_left_to_the_model() {
        let other = ("b.js", "const N = 2;\nexport const b = N;\n");
        let a = "let N = 1;\nexport function f(x) { if (x) { N = 3; } return N; }\n";
        assert!(run("t.js", None, &[("a.js", a), other], true, &[]).unwrap_err().contains("no puedo asegurar"));
        // Lo publicado con `export { N }` conserva su nombre; cambia el privado del otro archivo
        let m = run("t.js", None, &[("a.js", "const N = 1;\nexport { N };\n"), other], true, &[]).unwrap();
        assert!(m.text.contains("const N = 1;\nexport { N };") && m.text.contains("const b = N_B;"), "{}", m.text);
        let e = run("t.js", None, &[("a.js", "module.exports = { a: 1 };\n"), ("c.js", "module.exports = { c: 1 };\n")], true, &[]).unwrap_err();
        assert!(e.contains("module.exports"));
        assert!(run("t.js", None, &[("a.js", "function x( {\n")], true, &[]).unwrap_err().contains("no pude analizar"));
        assert!(run("t.py", None, &[("a.js", "let a;\n")], true, &[]).is_err());
        // Python: un parámetro o un texto con variables que se llaman igual
        let py = ("b.py", "N = 2\n\ndef b():\n    return N\n");
        for a in ["N = 1\n\ndef f(N=N):\n    return N\n", "N = 1\n\ndef f():\n    return f\"{N}\"\n", "N = 1\n\nclass C:\n    N = 3\n"] {
            assert!(run("t.py", None, &[("a.py", a), py], true, &[]).unwrap_err().contains("no puedo asegurar"), "{}", a);
        }
    }

    #[test]
    fn python_keeps_decorators_docstrings_and_import_order() {
        let a = "\"\"\"Doc A.\"\"\"\nfrom __future__ import annotations\nimport os\n\nLIMITE = 5\n\n\n@decora(\n    1,\n)\ndef f(x):\n    # nota\n# al margen\n    return g(LIMITE=2) + LIMITE + x.LIMITE\n\n\nclass A:\n    pass\n";
        let b = "\"\"\"Doc B.\"\"\"\nimport os, sys\nfrom .a import A\n\nLIMITE = 9\n\n\nasync def h():\n    return A, LIMITE, os, sys\n";
        let m = run("p/t.py", None, &[("p/a.py", a), ("p/b.py", b)], true, &[]).unwrap();
        assert!(m.text.starts_with("\"\"\"Doc A.\"\"\"\n\nfrom __future__ import annotations\nimport os\nimport sys\n\nLIMITE_A = 5\n"), "{}", m.text);
        for s in ["@decora(\n    1,\n)\ndef f(x):", "return g(LIMITE=2) + LIMITE_A + x.LIMITE", "return A, LIMITE_B, os, sys"] {
            assert!(m.text.contains(s), "falta {}\n{}", s, m.text);
        }
        assert!(!m.text.contains("from .a") && !m.text.contains("Doc B"));
        let m = run("t.py", None, &[("a.py", "import os\nimport os.path\nA = os\n"), ("b.py", "import os.path\nB = os\n")], false, &[]).unwrap();
        assert_eq!(m.text, "import os\nimport os.path\n\nA = os\n\nB = os\n");
    }

    #[test]
    fn rust_types_travel_with_their_impls() {
        let a = "use std::collections::{HashMap, HashSet};\nuse std::fmt;\n\nconst MAX: usize = 3;\n\n/// Doc\n#[derive(Debug, Clone)]\npub struct Caja<'a> {\n    max: &'a str,\n}\n\nimpl<'a> Caja<'a> {\n    pub fn max(&self) -> usize { MAX + self.max.len() }\n}\n\nimpl fmt::Display for Caja<'_> {\n    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result { write!(f, \"{{MAX}}{}\", 'x') }\n}\n\nfn suelta() -> HashMap<u8, HashSet<u8>> { HashMap::new() }\n";
        let m = run("src/t.rs", None, &[("src/a.rs#Caja", a)], false, &[]).unwrap();
        assert!(m.text.contains("#[derive(Debug, Clone)]\npub struct Caja<'a>") && m.text.contains("impl fmt::Display for Caja") && m.text.contains("const MAX"), "{}", m.text);
        assert!(!m.text.contains("suelta") && m.text.contains("use std::collections::HashSet;"));
        // Comentarios y atributos de cabecera: solo los del primero, y arriba del todo
        let (x, y) = ("//! Doc X.\n#![allow(dead_code)]\nuse a::b;\n#[cfg(unix)]\nuse c::d;\n#[cfg(windows)]\nuse e::d;\nfn x() {}\n", "//! Doc Y.\n\nuse a::b;\nfn y() {}\n");
        let m = run("src/t.rs", None, &[("src/x.rs", x), ("src/y.rs", y)], false, &[]).unwrap();
        assert_eq!(m.text, "//! Doc X.\n#![allow(dead_code)]\n\nuse a::b;\n#[cfg(unix)] use c::d;\n#[cfg(windows)] use e::d;\n\nfn x() {}\n\nfn y() {}\n");
        let b = "const MAX: usize = 9;\n\npub fn tope() -> usize { MAX + usize::MAX }\n";
        let m = run("src/t.rs", None, &[("src/b.rs", b), ("src/c.rs", "const MAX: i8 = 1;\npub fn otra() -> i8 { self::MAX }\n")], true, &[]).unwrap();
        assert!(m.text.contains("{ MAX_B + usize::MAX }") && m.text.contains("{ self::MAX_C }"), "{}", m.text);
    }

    #[test]
    fn tricky_javascript_is_split_where_it_should() {
        let src = "const re = /[/'\"]\\//g, { a, b: c, d = 1 } = x;\nconst largo =\n  1 +\n2;\nexport default class {\n}\nlet m: Map<string, number> = new Map<string, number>(), k = 2;\nfoo()\n  .then(() => `a${`b${1}`}`);\nexport type T = Foo<Bar>\nexport const u = 4 / 2 / 1;\n";
        let u = Unit::new(Lang::Js, Path::new("a.ts"), src).unwrap();
        let names: Vec<String> = u.items.iter().map(|i| i.names.join(",")).collect();
        assert_eq!(names, ["re,a,c,d", "largo", "default", "m,k", "", "T", "u"]);
    }

    #[test]
    fn lines_and_other_languages_are_copied_as_they_are() {
        let m = run("t.go", None, &[("a.go#L2-3", "a\nb\nc\nd\n"), ("b.go", "x\n")], false, &[]).unwrap();
        assert_eq!(m.text, "b\nc\n\nx\n");
        assert!(m.notes[0].contains("literal"));
        assert!(run("t.go", None, &[("a.go#L2-9", "a\nb\n")], false, &[]).unwrap_err().contains("2 líneas"));
        assert!(run("t.go", None, &[("a.go#Cosa", "a\n")], false, &[]).is_err());
        assert!(parse_pick("a.go#L5-2").is_err());
    }

    #[test]
    fn requests_about_existing_code_get_the_exact_call() {
        let d = std::env::temp_dir().join(format!("oai-hint-{}", std::process::id()));
        std::fs::create_dir_all(d.join("src/modulos")).unwrap();
        for f in ["src/modulos/a.js", "src/modulos/b.js", "src/app.js", "util.py", "otro.py"] {
            std::fs::write(d.join(f), "x").unwrap();
        }
        let call = |t: &str| hint(&d, t).map(|h| h[h.find('{').unwrap()..=h.find('}').unwrap()].to_string());
        for (text, want) in [
            ("Une las clases de src/modulos/ en un solo archivo, src/todo.js, que no importe nada de src/modulos/.", Some(r#"{"from":["src/modulos/*.js"],"on_conflict":"rename","path":"src/todo.js"}"#)),
            ("Crea src/todo.js que exporte las 8 clases de src/modulos/a.js y `src/modulos/b.js`", Some(r#"{"from":["src/modulos/a.js","src/modulos/b.js"],"on_conflict":"rename","path":"src/todo.js"}"#)),
            ("merge util.py and otro.py into all.py", Some(r#"{"from":["util.py","otro.py"],"on_conflict":"rename","path":"all.py"}"#)),
            ("Extrae la clase Menu de src/app.js a src/menu.js", Some(r#"{"from":["src/app.js"],"path":"src/menu.js"}"#)),
            ("Mueve el botón a la derecha en src/app.js", None),
            ("Corrige el fallo de src/modulos/a.js y de src/modulos/b.js", None),
            ("Une las tablas de docs/manual.md", None),
        ] {
            assert_eq!(call(text).as_deref(), want, "{}", text);
        }
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn retyping_a_file_is_noticed_and_new_code_is_not() {
        let d = std::env::temp_dir().join(format!("oai-retype-{}", std::process::id()));
        std::fs::create_dir_all(&d).unwrap();
        let body = |k: &str, n: usize| (0..n).map(|i| format!("  const {}{} = calcular({});\n", k, i, i)).collect::<String>();
        let (a, b, t) = (d.join("a.js"), d.join("b.js"), d.join("todo.js"));
        std::fs::write(&a, body("a", 60)).unwrap();
        std::fs::write(&b, body("b", 60)).unwrap();
        let known = [a.clone(), b.clone(), t.clone()];
        assert_eq!(retyped(&(body("a", 30) + &body("b", 30) + &body("z", 20)), &t, &known), Some(vec![a.clone(), b]));
        assert_eq!(retyped(&(body("a", 30) + &body("z", 60)), &t, &known), None);
        assert_eq!(retyped(&body("a", 20), &t, &known), None);
        // Reescribir el propio archivo no es copiar otro
        assert_eq!(retyped(&body("a", 60), &a, std::slice::from_ref(&a)), None);
        let _ = std::fs::remove_dir_all(&d);
    }
}
