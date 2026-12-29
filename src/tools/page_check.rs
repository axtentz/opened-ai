//! Comprobación de las páginas HTML escritas en una petición: la hace el programa en un navegador real,
//! sin gastar tokens. El modelo solo interviene si algo falla, y recibe el fallo concreto.

use crate::config::HarnessConfig;
use crate::core::sandbox;
use crate::tools::{cdp, static_server, vision_cdp};
use std::path::{Path, PathBuf};
use std::time::Duration;

const MAX_PAGES: usize = 3;
const TIMEOUT: Duration = Duration::from_secs(75);

#[derive(Default)]
pub struct PageCheck {
    /// Fallos seguros: página en blanco, errores de JavaScript, enlaces rotos, contenido que se sale.
    pub broken: Vec<String>,
    /// Por revisar: un botón sin efecto visible puede ser intencionado.
    pub doubtful: Vec<String>,
    /// Lo que se comprobó de verdad.
    pub checked: Vec<String>,
    /// Lo que no se pudo comprobar y por qué.
    pub skipped: Vec<String>,
}

/// Plantillas y fragmentos no se abren solos: darían fallos falsos.
fn is_whole_page(html: &str) -> bool {
    let l = html.to_lowercase();
    (l.contains("<html") || l.contains("<body") || l.contains("<!doctype html")) && !l.contains("{%") && !l.contains("{{")
}

pub async fn check_pages(config: &HarnessConfig, workspace: &Path, pages: &[PathBuf]) -> PageCheck {
    let mut out = PageCheck::default();
    let whole: Vec<&PathBuf> =
        pages.iter().filter(|p| std::fs::read(p).is_ok_and(|b| is_whole_page(&String::from_utf8_lossy(&b)))).collect();
    if whole.is_empty() {
        return out;
    }
    let browser = match vision_cdp::find_browser(&config.vision.browser_path) {
        Ok(b) => b,
        Err(e) => {
            out.skipped.push(format!("páginas HTML sin comprobar: {}", e));
            return out;
        }
    };
    for page in whole.iter().take(MAX_PAGES) {
        let rel = sandbox::display_rel(&workspace.canonicalize().unwrap_or_else(|_| workspace.to_path_buf()), page);
        let served = static_server::tool_serve_folder(&rel, workspace).await;
        let Some(url) = served.lines().next().and_then(|l| l.strip_prefix("URL: ")) else {
            out.skipped.push(format!("`{}`: {}", rel, served));
            continue;
        };
        match cdp::check_page(&browser, &vision_cdp::browser_flags(), url, config.vision.settle_ms, TIMEOUT).await {
            Ok(r) => {
                out.broken.extend(r.broken.iter().map(|b| format!("`{}`: {}", rel, b)));
                if !r.inert.is_empty() {
                    out.doubtful.push(format!("`{}`: al pulsarlos no cambia nada: {}", rel, r.inert.join(", ")));
                }
                if !r.external.is_empty() {
                    out.doubtful.push(format!("`{}`: no respondió un servidor externo: {}", rel, r.external.join("; ")));
                }
                out.checked.push(format!("`{}` en escritorio y móvil, {} botones pulsados", rel, r.buttons));
            }
            Err(e) => out.skipped.push(format!("`{}`: {}", rel, e)),
        }
    }
    if whole.len() > MAX_PAGES {
        out.skipped.push(format!("{} páginas más", whole.len() - MAX_PAGES));
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn templates_and_fragments_are_not_opened() {
        assert!(is_whole_page("<!DOCTYPE html><html><body>hola</body></html>"));
        assert!(!is_whole_page("<div>trozo</div>"));
        assert!(!is_whole_page("<html><body>{{ usuario }}</body></html>"));
    }

    /// Navegador real: se salta donde no haya uno instalado.
    #[tokio::test]
    async fn real_browser_finds_blank_pages_and_dead_buttons() {
        let cfg: HarnessConfig = serde_yaml::from_str("agents:\n  ti_manager:\n    model: m\n").unwrap();
        if vision_cdp::find_browser("").is_err() {
            return;
        }
        let ws = std::env::temp_dir().join(format!("oai_page_{}", std::process::id()));
        std::fs::create_dir_all(&ws).unwrap();
        let page = |name: &str, body: &str| {
            let p = ws.join(name);
            std::fs::write(&p, format!("<!DOCTYPE html><html class=\"no-js\"><head><meta name=\"viewport\" content=\"width=device-width\"></head>{}</html>", body)).unwrap();
            p.canonicalize().unwrap()
        };
        let blank = page("blank.html", "<style>.no-js{display:none}</style><body><h1>Hola</h1><script>process.env.X</script></body>");
        let mixed = page(
            "mixed.html",
            "<body><h1>Hola</h1><button onclick=\"document.querySelector('h1').textContent+='!'\">Vivo</button><button>Muerto</button><button onclick=\"alert(1)\">Avisa</button><button class=\"active\">Todas</button><button onclick=\"fetch('/borrar',{method:'DELETE'}).then(r=>{if(!r.ok)console.error('salio')})\">Borrar</button><a href=\"#nada\">x</a></body>",
        );
        let good = page("good.html", "<body><h1 id=\"a\">Hola</h1><a href=\"#a\">subir</a></body>");
        let (blank, mixed, good) = ([blank], [mixed], [good]);
        let (b, m, g) = tokio::join!(check_pages(&cfg, &ws, &blank), check_pages(&cfg, &ws, &mixed), check_pages(&cfg, &ws, &good));
        let all = format!("{:?} {:?} | {:?} {:?} {:?} | {:?} {:?}", b.broken, b.skipped, m.broken, m.doubtful, m.skipped, g.broken, g.skipped);
        assert!(b.broken.iter().any(|x| x.contains("EN BLANCO")) && b.broken.iter().any(|x| x.contains("process is not defined")), "{}", all);
        assert!(m.broken.len() == 1 && m.broken[0].contains("#nada"), "{}", all);
        assert!(m.doubtful.len() == 1 && m.doubtful[0].contains("Muerto"), "{}", all);
        assert!(!m.doubtful[0].contains("Borrar") && !m.doubtful[0].contains("Vivo") && !m.doubtful[0].contains("Avisa") && !m.doubtful[0].contains("Todas"), "{}", all);
        assert!(g.broken.is_empty() && g.doubtful.is_empty() && g.checked.len() == 1, "{}", all);
        let _ = std::fs::remove_dir_all(&ws);
    }

    /// Páginas ajenas al repo: `OAI_PAGES=<carpeta;carpeta> cargo test given_pages -- --ignored --nocapture`
    #[tokio::test]
    #[ignore]
    async fn given_pages() {
        let cfg: HarnessConfig = serde_yaml::from_str("agents:\n  ti_manager:\n    model: m\n").unwrap();
        for dir in std::env::var("OAI_PAGES").unwrap_or_default().split(';').filter(|d| !d.is_empty()) {
            let ws = PathBuf::from(dir).canonicalize().unwrap();
            let t = std::time::Instant::now();
            let r = check_pages(&cfg, &ws, &[ws.join("index.html")]).await;
            println!("== {} ({:.0}s)\n  fallos {:#?}\n  dudosos {:?}\n  {:?} {:?}", dir, t.elapsed().as_secs_f64(), r.broken, r.doubtful, r.checked, r.skipped);
        }
    }
}
