//! Lo que `web_rag` recuerda durante la sesión: páginas ya descargadas, qué direcciones se abrieron de
//! verdad y cuáles solo aparecieron en una lista. Y cómo llegar a lo buscado dentro de una página larga.

use crate::tools::web_search::{fold, mentions, terms};
use regex::Regex;
use std::collections::{HashMap, HashSet};
use std::sync::{LazyLock, Mutex};
use std::time::{Duration, Instant};

const FRESH: Duration = Duration::from_secs(15 * 60);

/// Caché pequeña en memoria: se olvida al cerrar `oai` y cada entrada caduca a los 15 minutos.
pub struct Cache<T> {
    items: Mutex<Vec<(String, Instant, usize, T)>>,
    max_size: usize,
}

impl<T: Clone> Cache<T> {
    pub const fn new(max_size: usize) -> Self {
        Self { items: Mutex::new(Vec::new()), max_size }
    }

    pub fn get(&self, key: &str) -> Option<T> {
        let items = self.items.lock().ok()?;
        items.iter().find(|(k, at, ..)| k == key && at.elapsed() < FRESH).map(|(.., v)| v.clone())
    }

    /// `size`: lo que ocupa. Sale lo más antiguo hasta que quepa.
    pub fn put(&self, key: &str, size: usize, value: T) {
        let Ok(mut items) = self.items.lock() else { return };
        items.retain(|(k, at, ..)| k != key && at.elapsed() < FRESH);
        items.push((key.to_string(), Instant::now(), size, value));
        while items.iter().map(|i| i.2).sum::<usize>() > self.max_size {
            items.remove(0);
        }
    }
}

// ───────────────────────────── Direcciones abiertas y citadas ─────────────────────────────

#[derive(Default)]
struct Links {
    opened: HashSet<String>,
    failed: HashSet<String>,
    /// Vistas en resultados o en páginas, con la búsqueda que las trajo.
    listed: HashMap<String, Option<String>>,
    /// Las que dio el usuario o ya estaban en el proyecto: nadie tiene que justificarlas.
    given: HashSet<String>,
    /// Las que un agente citó sin abrir: releer su propio texto no las da por buenas.
    doubted: HashSet<String>,
}

/// Para todo el proceso: el subagente que investiga y quien escribe el informe no son el mismo agente.
static LINKS: LazyLock<Mutex<Links>> = LazyLock::new(Mutex::default);

/// La misma página escrita de varias formas debe contar como una.
pub fn same_page(url: &str) -> String {
    let u = url.trim().trim_end_matches(['.', ',', ';', ':', '!', '?', '*', '_', '`', '\'']);
    let u = u.split('#').next().unwrap_or(u);
    let u = u.split_once("://").map_or(u, |(_, rest)| rest);
    let u = u.strip_prefix("www.").unwrap_or(u).trim_end_matches('/');
    let (host, path) = u.split_once('/').unwrap_or((u, ""));
    let host = host.to_lowercase();
    // El archivo original de GitHub y su página son la misma fuente
    if host == "raw.githubusercontent.com" {
        let path = path.replacen("/refs/heads/", "/", 1);
        let mut p = path.splitn(3, '/');
        if let (Some(owner), Some(repo), Some(rest)) = (p.next(), p.next(), p.next()) {
            return format!("github.com/{}/{}/blob/{}", owner, repo, rest);
        }
    }
    format!("{}/{}", host, path)
}

/// Direcciones de internet que aparecen en un texto, sin repetir y en orden.
pub fn urls_in(text: &str) -> Vec<String> {
    static R: LazyLock<Regex> = LazyLock::new(|| Regex::new(r#"https?://[^\s<>"'`|\\\]]+"#).unwrap());
    let mut seen = HashSet::new();
    R.find_iter(text)
        .filter_map(|m| {
            let mut u = m.as_str().trim_end_matches(['.', ',', ';', ':', '!', '?', '*', '_']);
            // `[texto](https://…)`: el paréntesis cierra el enlace, salvo que la dirección abra uno
            while u.ends_with(')') && u.matches(')').count() > u.matches('(').count() {
                u = u[..u.len() - 1].trim_end_matches(['.', ',', ';', ':']);
            }
            seen.insert(same_page(u)).then(|| u.to_string())
        })
        .collect()
}

/// Anota lo que enseñó una llamada a `web_rag`.
pub fn note_call(url: Option<&str>, query: Option<&str>, output: &str, ok: bool) {
    let Ok(mut l) = LINKS.lock() else { return };
    if let Some(u) = url {
        if ok {
            l.opened.insert(same_page(u));
        } else if output.contains("respondió HTTP 4") {
            l.failed.insert(same_page(u));
        }
    }
    if !ok {
        return;
    }
    for line in output.lines().filter_map(|l| l.strip_prefix("[Fuente: ")) {
        if let Some(u) = line.split(" | ").next() {
            l.opened.insert(same_page(u));
        }
    }
    let query = query.filter(|_| url.is_none()).map(str::to_string);
    for u in urls_in(output) {
        let e = l.listed.entry(same_page(&u)).or_default();
        if query.is_some() {
            *e = query.clone();
        }
    }
}

pub fn note_given(text: &str) {
    let urls = urls_in(text);
    if let (false, Ok(mut l)) = (urls.is_empty(), LINKS.lock()) {
        let known: Vec<String> = urls.iter().map(|u| same_page(u)).filter(|u| !l.doubted.contains(u)).collect();
        l.given.extend(known);
    }
}

/// La búsqueda que trajo esta página: dice qué interesa de ella cuando el modelo solo da la `url`.
pub fn wanted_from(url: &str) -> Option<String> {
    LINKS.lock().ok()?.listed.get(&same_page(url)).cloned().flatten()
}

/// Lo que se sabe de los enlaces citados en `text` que nadie abrió. `None` si no hay nada que decir o si
/// en esta sesión no se ha investigado en la web.
pub fn unopened_note(text: &str, skip: &mut HashSet<String>) -> Option<String> {
    let mut l = LINKS.lock().ok()?;
    if l.listed.is_empty() && l.opened.is_empty() {
        return None;
    }
    unopened(&mut l, text, skip)
}

fn unopened(l: &mut Links, text: &str, skip: &mut HashSet<String>) -> Option<String> {
    let (mut failed, mut summary, mut unknown) = (Vec::new(), Vec::new(), Vec::new());
    for u in urls_in(text) {
        let key = same_page(&u);
        let host = key.split(['/', ':']).next().unwrap_or("");
        let local = !host.contains('.') || host.starts_with("127.") || host.ends_with("example.com") || host.ends_with("example.org");
        if local || l.opened.contains(&key) || l.given.contains(&key) || !skip.insert(key.clone()) {
            continue;
        }
        l.doubted.insert(key.clone());
        if l.failed.contains(&key) {
            failed.push(u);
        } else if l.listed.contains_key(&key) {
            summary.push(u);
        } else {
            unknown.push(u);
        }
    }
    let list = |v: &[String]| {
        let more = v.len().saturating_sub(4);
        format!("{}{}", v.iter().take(4).cloned().collect::<Vec<_>>().join(" , "), if more > 0 { format!(" y {} más", more) } else { String::new() })
    };
    let parts: Vec<String> = [
        (failed, "dio error al abrirlo"),
        (unknown, "no salió en ninguna búsqueda ni página leída, puede no existir"),
        (summary, "solo se vio en una lista, no se abrió"),
    ]
    .iter()
    .filter(|(v, _)| !v.is_empty())
    .map(|(v, why)| format!("{} ({})", list(v), why))
    .collect();
    (!parts.is_empty()).then(|| parts.join("; "))
}

// ───────────────────────────── Lo buscado dentro de una página ─────────────────────────────

struct Block {
    text: String,
    /// Posición en caracteres dentro de la página.
    at: usize,
    heading: String,
}

/// Trozos de unos 500 caracteres que no cortan párrafos, con el título bajo el que están.
fn blocks(text: &str) -> Vec<Block> {
    const SIZE: usize = 500;
    let mut out: Vec<Block> = Vec::new();
    let (mut at, mut heading, mut open) = (0, String::new(), false);
    for line in text.split_inclusive('\n') {
        let n = line.chars().count();
        let is_heading = line.starts_with('#') && line.trim_start_matches('#').starts_with(' ');
        if is_heading {
            heading = line.trim_start_matches('#').trim().chars().take(70).collect();
        }
        let full = out.last().is_some_and(|b| {
            let len = b.text.chars().count();
            len + n > SIZE * 2 || (len >= SIZE && line.trim().is_empty())
        });
        if !open || is_heading || full {
            out.push(Block { text: String::new(), at, heading: heading.clone() });
            open = true;
        }
        if let Some(b) = out.last_mut() {
            b.text.push_str(line);
        }
        at += n;
    }
    out.retain(|b| !b.text.trim().is_empty());
    out
}

/// El comienzo de la página y los tramos que hablan de `query`, en su orden y diciendo en qué parte están.
/// `None` si la página no dice nada en particular de lo buscado: entonces conviene leerla seguida.
pub fn focus(text: &str, query: &str, max_chars: usize, part_size: usize) -> Option<String> {
    let terms = terms(query);
    let blocks = blocks(text);
    let has: Vec<Vec<bool>> = blocks
        .iter()
        .map(|b| {
            let f = fold(&format!("{}\n{}", b.heading, b.text));
            terms.iter().map(|t| mentions(&f, t)).collect()
        })
        .collect();
    // Una palabra que sale en todas partes no orienta; una que sale en pocas, sí
    let weight: Vec<f64> = (0..terms.len())
        .map(|t| {
            let n = has.iter().filter(|h| h[t]).count();
            if n == 0 { 0.0 } else { (blocks.len() as f64 / n as f64).ln() }
        })
        .collect();
    let own: Vec<f64> = has.iter().map(|h| h.iter().zip(&weight).filter(|(h, _)| **h).map(|(_, w)| w).sum()).collect();
    let best = own.iter().cloned().fold(0.0, f64::max);
    if best < 0.7 {
        return None;
    }
    // La respuesta suele venir justo después de donde se nombra lo buscado
    let score = |i: usize| own[i] + if i > 0 { own[i - 1] * 0.4 } else { 0.0 };
    let mut order: Vec<usize> = (0..blocks.len()).filter(|i| score(*i) >= best * 0.3).collect();
    order.sort_by(|a, b| score(*b).total_cmp(&score(*a)).then(a.cmp(b)));

    const LABEL: usize = 95;
    let intro: String = blocks[0].text.chars().take(max_chars / 5).collect();
    let mut left = max_chars.saturating_sub(intro.chars().count() + LABEL);
    let mut chosen: Vec<usize> = Vec::new();
    for i in order.into_iter().filter(|i| *i > 0) {
        let cost = blocks[i].text.chars().count() + LABEL;
        if cost <= left {
            left -= cost;
            chosen.push(i);
        }
    }
    if chosen.is_empty() {
        return None;
    }
    chosen.sort_unstable();
    let mut out = intro.trim_end().to_string();
    let mut last = 0;
    for i in chosen {
        let b = &blocks[i];
        if i != last + 1 || last == 0 {
            let title = if b.heading.is_empty() || b.text.starts_with('#') { String::new() } else { format!(" · {}", b.heading) };
            out.push_str(&format!("\n\n[… parte {}{}]", b.at / part_size + 1, title));
        }
        out.push('\n');
        out.push_str(b.text.trim_end());
        last = i;
    }
    Some(out)
}

/// Lo que queda de una página al retirarla del contexto: qué parte se leyó, qué palabras de lo buscado no
/// salen en ella y las pocas líneas que más hablan de ello. Que algo no salga es un dato: sin él se reabre.
pub fn digest(page: &str, asked: &str) -> Vec<String> {
    const LINES: usize = 5;
    let mut all = page.lines().filter(|l| !l.trim().is_empty()).skip(1);
    let part = all.next().and_then(|head| head.split(" | ").nth(2)).unwrap_or("").trim_end_matches(']');
    let lines: Vec<&str> = all.collect();
    let terms = terms(asked);
    let folded: Vec<String> = lines.iter().map(|l| fold(l)).collect();
    let count: Vec<usize> = terms.iter().map(|t| folded.iter().filter(|l| mentions(l, t)).count()).collect();
    let missing: Vec<&str> = terms.iter().zip(&count).filter(|(_, n)| **n == 0).map(|(t, _)| t.as_str()).take(8).collect();
    let mut first = format!("leída ({})", part);
    if !missing.is_empty() {
        first.push_str(&format!("; en lo leído no sale: {}", missing.join(", ")));
    }
    let score = |l: &str| -> f64 { terms.iter().zip(&count).filter(|(t, n)| **n > 0 && mentions(l, t)).map(|(_, n)| ((lines.len() + 1) as f64 / *n as f64).ln()).sum() };
    let scores: Vec<f64> = folded.iter().map(|l| score(l)).collect();
    let best = scores.iter().cloned().fold(0.0, f64::max);
    let mut order: Vec<usize> = (0..lines.len()).filter(|i| best > 0.0 && scores[*i] >= best * 0.4).collect();
    order.sort_by(|a, b| scores[*b].total_cmp(&scores[*a]).then(a.cmp(b)));
    order.truncate(LINES);
    order.sort_unstable();
    let mut out = vec![first];
    out.extend(order.into_iter().map(|i| lines[i].trim().chars().take(240).collect()));
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_same_page_written_differently_counts_once() {
        for (a, b) in [
            ("https://www.Rust-lang.org/learn/", "http://rust-lang.org/learn#top"),
            ("https://raw.githubusercontent.com/a/b/main/x/info.toml", "https://github.com/a/b/blob/main/x/info.toml"),
            ("https://raw.githubusercontent.com/a/b/refs/heads/main/x.md", "https://github.com/a/b/blob/main/x.md"),
        ] {
            assert_eq!(same_page(a), same_page(b));
        }
        assert_ne!(same_page("https://a.dev/X"), same_page("https://a.dev/x"), "la ruta distingue mayúsculas");
        let found = urls_in("Ver [guía](https://a.dev/g), https://es.wikipedia.org/wiki/Rust_(lenguaje). Y `https://a.dev/g/`.");
        assert_eq!(found, ["https://a.dev/g", "https://es.wikipedia.org/wiki/Rust_(lenguaje)"]);
    }

    #[test]
    fn cited_links_nobody_opened_are_told_once() {
        let mut l = Links::default();
        l.opened.insert(same_page("https://a.dev/leida"));
        l.failed.insert(same_page("https://a.dev/rota"));
        l.listed.insert(same_page("https://a.dev/lista"), None);
        l.given.insert(same_page("https://a.dev/pedida"));
        let text = "https://a.dev/pedida https://a.dev/leida https://a.dev/rota https://a.dev/lista https://a.dev/inventada http://localhost:3000/x";
        let mut told = HashSet::new();
        let note = unopened(&mut l, text, &mut told).unwrap();
        assert!(!note.contains("leida") && !note.contains("pedida") && !note.contains("localhost"), "{}", note);
        assert!(note.contains("rota (dio error") && note.contains("inventada (no salió") && note.contains("lista (solo se vio"), "{}", note);
        assert!(unopened(&mut l, text, &mut told).is_none(), "no se repite el aviso");
    }

    #[test]
    fn a_cache_forgets_the_oldest_when_full() {
        let c: Cache<u8> = Cache::new(10);
        c.put("a", 6, 1);
        c.put("a", 6, 2);
        assert_eq!(c.get("a"), Some(2));
        c.put("b", 6, 3);
        assert_eq!((c.get("a"), c.get("b")), (None, Some(3)));
    }

    #[test]
    fn a_long_page_goes_straight_to_what_was_searched() {
        let filler = |n: usize| format!("## Tema {n}\n\n{}\n\n", "El programa funciona con archivos normales del sistema. ".repeat(12));
        let mut page = String::from("# Manual\n\nEl programa sirve para todo.\n\n");
        (0..20).for_each(|n| page.push_str(&filler(n)));
        page.push_str("## Subcomandos\n\nLa terminal acepta estos:\n- reset\n- hint\n\n");
        (20..30).for_each(|n| page.push_str(&filler(n)));
        let out = focus(&page, "subcomandos de la terminal del programa", 2000, 2000).unwrap();
        assert!(out.starts_with("# Manual") && out.contains("- hint") && out.chars().count() <= 2000, "{}", out);
        let part: usize = out.split("[… parte ").nth(1).unwrap().split(|c: char| !c.is_ascii_digit()).next().unwrap().parse().unwrap();
        let there: String = page.chars().skip((part - 1) * 2000).take(2000).collect();
        assert!(there.contains("## Subcomandos"), "la parte indicada es la correcta");
        // Lo que sale en todas partes o en ninguna no orienta
        assert!(focus(&page, "programa", 2000, 2000).is_none() && focus(&page, "kubernetes", 2000, 2000).is_none());
    }
}
