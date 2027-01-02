//! Descargas de `web_rag`. Ninguna llega a la red privada, ni con una redirección ni con un dominio que
//! apunte a ella: se comprueba cada salto y la conexión usa las mismas IP que se comprobaron.
//!
//! El navegador que abre las páginas hechas con JavaScript tampoco tiene red propia: pide aquí.

use regex::Regex;
use reqwest::dns::{Addrs, Name, Resolve, Resolving};
use reqwest::header::{HeaderMap, AUTHORIZATION, CONTENT_TYPE, LOCATION};
use reqwest::{Client, Method, Response, StatusCode, Url};
use std::net::{IpAddr, SocketAddr};
use std::sync::{Arc, OnceLock};
use std::time::Duration;

const MAX_REDIRECTS: usize = 5;
pub const USER_AGENT: &str = "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/131.0.0.0 Safari/537.36";

fn is_private_ip(ip: &IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => {
            let o = v4.octets();
            v4.is_private()
                || v4.is_loopback()
                || v4.is_link_local()
                || o[0] == 0
                || o[0] >= 224 // multicast, reservadas y difusión
                || o[0] == 100 && (64..=127).contains(&o[1]) // CGNAT / Tailscale
        }
        IpAddr::V6(v6) => {
            let s = v6.segments();
            v6.is_loopback()
                || v6.is_unspecified()
                || v6.is_multicast()
                || (s[0] & 0xfe00) == 0xfc00 // ULA
                || (s[0] & 0xffc0) == 0xfe80 // link-local
                || v6.to_ipv4_mapped().is_some_and(|m| is_private_ip(&IpAddr::V4(m)))
                // NAT64: la IPv4 de destino va en los últimos 32 bits
                || s[..6] == [0x64, 0xff9b, 0, 0, 0, 0] && is_private_ip(&IpAddr::from([(s[6] >> 8) as u8, s[6] as u8, (s[7] >> 8) as u8, s[7] as u8]))
        }
    }
}

fn host_of(url: &Url) -> String {
    url.host_str().unwrap_or("").trim_matches(|c| c == '[' || c == ']').to_lowercase()
}

fn listed(host: &str, hosts: &[String]) -> bool {
    hosts.iter().any(|h| h.eq_ignore_ascii_case(host))
}

/// Anti-SSRF: rechaza URLs no http(s) y destinos que resuelven a red privada/loopback/metadata,
/// salvo hosts listados en `permissions.allowed_private_hosts`.
pub async fn check_url_allowed(url: &str, allowed_private: &[String]) -> Result<(), String> {
    let parsed = Url::parse(url).map_err(|e| format!("URL inválida `{}`: {}", url, e))?;
    if !matches!(parsed.scheme(), "http" | "https") {
        return Err(format!("esquema `{}` no permitido (solo http/https)", parsed.scheme()));
    }
    let host = host_of(&parsed);
    if host.is_empty() {
        return Err("URL sin host".into());
    }
    if listed(&host, allowed_private) {
        return Ok(());
    }
    if host == "localhost" || host.ends_with(".localhost") || host.ends_with(".local") || host.ends_with(".internal") {
        return Err(format!("host `{}` es local/privado (anti-SSRF)", host));
    }
    let addrs: Vec<IpAddr> = match host.parse::<IpAddr>() {
        Ok(ip) => vec![ip],
        Err(_) => tokio::net::lookup_host((host.as_str(), 0))
            .await
            .map(|it| it.map(|sa| sa.ip()).collect())
            .map_err(|e| format!("no se pudo resolver `{}`: {}", host, e))?,
    };
    if addrs.iter().any(is_private_ip) {
        return Err(format!(
            "`{}` resuelve a una IP privada/loopback (anti-SSRF). Añádelo a `permissions.allowed_private_hosts` si es intencional.",
            host
        ));
    }
    Ok(())
}

/// DNS de las conexiones: vuelve a comprobar las IP, por si el dominio cambió entre la revisión y la conexión.
struct PublicOnly {
    allowed: Vec<String>,
}

impl Resolve for PublicOnly {
    fn resolve(&self, name: Name) -> Resolving {
        let host = name.as_str().trim_matches(|c| c == '[' || c == ']').to_lowercase();
        let trusted = listed(&host, &self.allowed);
        Box::pin(async move {
            let addrs: Vec<SocketAddr> = tokio::net::lookup_host((host.as_str(), 0)).await?.collect();
            if !trusted && addrs.iter().any(|a| is_private_ip(&a.ip())) {
                return Err(format!("`{}` resuelve a una IP privada", host).into());
            }
            Ok(Box::new(addrs.into_iter()) as Addrs)
        })
    }
}

/// Proxy de salida del usuario: suele estar en la red privada y es de confianza.
fn proxy_hosts() -> Vec<String> {
    ["HTTP_PROXY", "HTTPS_PROXY", "ALL_PROXY"]
        .iter()
        .flat_map(|k| [k.to_string(), k.to_lowercase()])
        .filter_map(|k| std::env::var(k).ok())
        .filter_map(|v| Url::parse(&if v.contains("://") { v } else { format!("http://{}", v) }).ok())
        .map(|u| host_of(&u))
        .collect()
}

pub struct Fetched {
    pub url: Url,
    pub status: StatusCode,
    pub headers: HeaderMap,
    pub body: Vec<u8>,
    pub truncated: bool,
}

impl Fetched {
    pub fn kind(&self) -> String {
        content_type(&self.headers)
    }
}

pub fn content_type(h: &HeaderMap) -> String {
    h.get(CONTENT_TYPE).and_then(|v| v.to_str().ok()).unwrap_or("").to_lowercase()
}

pub struct Fetcher {
    client: Client,
    allowed: Vec<String>,
}

impl Fetcher {
    /// Para leer `url` y lo que ella pida. Los hosts privados permitidos solo valen si `url` ya es uno de
    /// ellos: una página de internet no puede mandar a `oai` a leerlos.
    pub fn for_page(url: &str, allowed_private: &[String]) -> Result<Self, String> {
        let own = Url::parse(url).is_ok_and(|u| listed(&host_of(&u), allowed_private));
        let allowed = if own { allowed_private.to_vec() } else { Vec::new() };
        let dns = PublicOnly { allowed: allowed.iter().cloned().chain(proxy_hosts()).collect() };
        let client = Client::builder()
            .timeout(Duration::from_secs(20))
            .redirect(reqwest::redirect::Policy::none())
            .dns_resolver(Arc::new(dns))
            .user_agent(USER_AGENT)
            .build()
            .map_err(|e| e.to_string())?;
        Ok(Self { client, allowed })
    }

    /// Respuesta final, aún sin descargar el cuerpo.
    pub async fn open(&self, method: Method, url: &str, headers: HeaderMap, body: Option<Vec<u8>>) -> Result<Response, String> {
        let mut url = Url::parse(url).map_err(|e| format!("URL inválida `{}`: {}", url, e))?;
        let (mut method, mut headers, mut body) = (method, headers, body);
        for _ in 0..=MAX_REDIRECTS {
            check_url_allowed(url.as_str(), &self.allowed).await?;
            let mut req = self.client.request(method.clone(), url.clone()).headers(headers.clone());
            if let Some(b) = &body {
                req = req.body(b.clone());
            }
            let resp = req.send().await.map_err(|e| connection_error(&e))?;
            let next = resp.status().is_redirection().then(|| resp.headers().get(LOCATION)).flatten().and_then(|l| url.join(l.to_str().ok()?).ok());
            let Some(next) = next else { return Ok(resp) };
            if matches!(resp.status().as_u16(), 301..=303) && method == Method::POST {
                (method, body) = (Method::GET, None);
                headers.remove(CONTENT_TYPE);
            }
            if host_of(&next) != host_of(&url) {
                headers.remove(AUTHORIZATION);
            }
            url = next;
        }
        Err("demasiadas redirecciones".into())
    }
}

/// Descarga el cuerpo hasta `cap` bytes.
pub async fn read_body(mut resp: Response, cap: usize) -> Result<Fetched, String> {
    let (url, status, headers) = (resp.url().clone(), resp.status(), resp.headers().clone());
    let (mut body, mut truncated) = (Vec::new(), false);
    while let Some(c) = resp.chunk().await.map_err(|e| connection_error(&e))? {
        body.extend_from_slice(&c);
        if body.len() > cap {
            body.truncate(cap);
            truncated = true;
            break;
        }
    }
    Ok(Fetched { url, status, headers, body, truncated })
}

pub fn connection_error(e: &reqwest::Error) -> String {
    if e.is_timeout() {
        "no respondió a tiempo".into()
    } else if e.is_connect() {
        "no acepta conexiones (¿está en marcha?)".into()
    } else {
        format!("falló: {}", e)
    }
}

/// Windows-1252 (0x80-0x9F); el resto coincide con ISO-8859-1.
pub(crate) const CP1252: [char; 32] = [
    '€', '\u{81}', '‚', 'ƒ', '„', '…', '†', '‡', 'ˆ', '‰', 'Š', '‹', 'Œ', '\u{8d}', 'Ž', '\u{8f}', '\u{90}', '‘', '’', '“', '”', '•', '–', '—', '˜', '™', 'š',
    '›', 'œ', '\u{9d}', 'ž', 'Ÿ',
];

fn latin(b: u8, iso15: bool) -> char {
    match (b, iso15) {
        (0x80..=0x9f, _) => CP1252[(b - 0x80) as usize],
        (0xa4, true) => '€',
        (0xa6, true) => 'Š',
        (0xa8, true) => 'š',
        (0xb4, true) => 'Ž',
        (0xb8, true) => 'ž',
        (0xbc, true) => 'Œ',
        (0xbd, true) => 'œ',
        (0xbe, true) => 'Ÿ',
        _ => b as char,
    }
}

/// Texto de una página según su codificación: la que demuestran los bytes antes que la declarada, que a
/// menudo está mal. Sin declarar ni ser UTF-8, se toma por Windows-1252, como hacen los navegadores.
pub fn decode(body: &[u8], content_type: &str) -> String {
    static CHARSET: OnceLock<Regex> = OnceLock::new();
    if let [a @ (0xff | 0xfe), b @ (0xff | 0xfe), rest @ ..] = body {
        if a != b {
            let little = *a == 0xff;
            let units: Vec<u16> = rest.as_chunks::<2>().0.iter().map(|p| if little { u16::from_le_bytes(*p) } else { u16::from_be_bytes(*p) }).collect();
            return String::from_utf16_lossy(&units);
        }
    }
    let body = body.strip_prefix(b"\xef\xbb\xbf").unwrap_or(body);
    let utf8 = String::from_utf8_lossy(body);
    let bad = utf8.matches('\u{fffd}').count();
    if bad == 0 || utf8.chars().filter(|c| !c.is_ascii()).count() > bad * 2 {
        return utf8.into_owned();
    }
    let re = CHARSET.get_or_init(|| Regex::new(r#"(?i)charset\s*=\s*["']?\s*([\w-]+)"#).unwrap());
    let head = String::from_utf8_lossy(&body[..body.len().min(4096)]);
    let name = re.captures(content_type).or_else(|| re.captures(&head)).map_or(String::new(), |c| c[1].to_lowercase());
    let iso15 = matches!(name.as_str(), "iso-8859-15" | "latin9" | "latin-9");
    if iso15 || matches!(name.as_str(), "" | "iso-8859-1" | "latin1" | "windows-1252" | "cp1252" | "us-ascii") {
        return body.iter().map(|b| latin(*b, iso15)).collect();
    }
    utf8.into_owned()
}

/// Nombres de los caracteres 160 a 255, en orden.
const LATIN_NAMES: &str = "nbsp iexcl cent pound curren yen brvbar sect uml copy ordf laquo not shy reg macr deg plusmn sup2 sup3 acute micro para middot cedil sup1 ordm raquo frac14 frac12 frac34 iquest Agrave Aacute Acirc Atilde Auml Aring AElig Ccedil Egrave Eacute Ecirc Euml Igrave Iacute Icirc Iuml ETH Ntilde Ograve Oacute Ocirc Otilde Ouml times Oslash Ugrave Uacute Ucirc Uuml Yacute THORN szlig agrave aacute acirc atilde auml aring aelig ccedil egrave eacute ecirc euml igrave iacute icirc iuml eth ntilde ograve oacute ocirc otilde ouml divide oslash ugrave uacute ucirc uuml yacute thorn yuml";

/// Convierte `&aacute;`, `&#225;` y `&#xe1;` en su carácter. En una sola pasada: `&amp;lt;` es el texto `&lt;`.
pub fn decode_entities(text: &str) -> String {
    static ENTITY: OnceLock<Regex> = OnceLock::new();
    let re = ENTITY.get_or_init(|| Regex::new(r"&(?:#([0-9]{1,7})|#[xX]([0-9a-fA-F]{1,6})|([A-Za-z][A-Za-z0-9]{1,8}));").unwrap());
    re.replace_all(text, |c: &regex::Captures| {
        let code = c.get(1).and_then(|m| m.as_str().parse().ok()).or_else(|| c.get(2).and_then(|m| u32::from_str_radix(m.as_str(), 16).ok()));
        let ch = match (code, c.get(3).map(|m| m.as_str())) {
            // Páginas antiguas escriben `&#147;` pensando en Windows-1252
            (Some(n @ 0x80..=0x9f), _) => Some(CP1252[(n - 0x80) as usize]),
            (Some(n), _) => char::from_u32(n).filter(|c| *c != '\0'),
            (None, Some(name)) => named_entity(name),
            _ => None,
        };
        match ch {
            Some('\u{a0}') => " ".to_string(),
            Some('\u{ad}') => String::new(),
            Some(ch) => ch.to_string(),
            None => c[0].to_string(),
        }
    })
    .into_owned()
}

fn named_entity(name: &str) -> Option<char> {
    Some(match name {
        "amp" => '&',
        "lt" => '<',
        "gt" => '>',
        "quot" => '"',
        "apos" => '\'',
        "euro" => '€',
        "ndash" => '–',
        "mdash" => '—',
        "lsquo" => '‘',
        "rsquo" => '’',
        "sbquo" => '‚',
        "ldquo" => '“',
        "rdquo" => '”',
        "bdquo" => '„',
        "bull" => '•',
        "hellip" => '…',
        "trade" => '™',
        "minus" => '−',
        "le" => '≤',
        "ge" => '≥',
        "ne" => '≠',
        "infin" => '∞',
        "larr" => '←',
        "rarr" => '→',
        "uarr" => '↑',
        "darr" => '↓',
        "ensp" | "emsp" | "thinsp" => ' ',
        "zwnj" | "zwj" => '\u{ad}',
        _ => char::from_u32(160 + LATIN_NAMES.split(' ').position(|n| n == name)? as u32)?,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn ssrf_targets_are_blocked() {
        for u in [
            "http://127.0.0.1:8080/upstream/x/slots/0?action=save",
            "http://169.254.169.254/latest/meta-data/",
            "http://localhost:3000",
            // Con punto final es el mismo equipo, pero no el mismo texto
            "http://localhost.:3000",
            "http://192.168.1.1/admin",
            "http://0.1.2.3/",
            "http://2130706433/",
            "http://[::1]/",
            "http://[::ffff:10.0.0.1]/",
            "http://[64:ff9b::a00:1]/",
            "file:///etc/passwd",
        ] {
            assert!(check_url_allowed(u, &[]).await.is_err(), "{}", u);
        }
        assert!(check_url_allowed("http://192.168.1.50:8888", &["192.168.1.50".to_string()]).await.is_ok());
        assert!(check_url_allowed("https://93.184.215.14/", &[]).await.is_ok());
    }

    #[tokio::test]
    async fn the_connection_itself_refuses_names_that_point_home() {
        let dns = |allowed: &[&str]| PublicOnly { allowed: allowed.iter().map(|s| s.to_string()).collect() };
        assert!(dns(&[]).resolve("localhost".parse().unwrap()).await.is_err());
        assert!(dns(&["localhost"]).resolve("localhost".parse().unwrap()).await.is_ok());
    }

    #[test]
    fn spanish_text_is_read_whatever_its_encoding() {
        let want = "<p>Año, acción — «sí» 5 €</p>";
        assert_eq!(decode(want.as_bytes(), "text/html; charset=iso-8859-1"), want, "la declaración está mal");
        assert_eq!(decode(b"<p>A\xf1o, acci\xf3n \x97 \xabs\xed\xbb 5 \x80</p>", "text/html"), want);
        assert_eq!(decode(b"<meta charset='iso-8859-15'>5 \xa4 a\xf1o", "text/html"), "<meta charset='iso-8859-15'>5 € año");
        assert_eq!(decode(b"\xff\xfeA\0\xf1\0o\0", ""), "Año");
        // Un byte suelto o un corte a mitad de letra no estropean el resto
        assert!(decode(b"a\xc3\xb1o \xc3\xb3 \xc3\xad \xc3\xa1 \xc3", "").starts_with("año ó í á"));
    }

    #[test]
    fn entities_become_their_character_once() {
        assert_eq!(decode_entities("Espa&ntilde;a &aacute;&Eacute;&uuml;&yuml; &#243; &#xF1; &iquest;s&iacute;&#63; &euro;5&nbsp;&mdash; &#147;x&#148;"), "España áÉüÿ ó ñ ¿sí? €5 — “x”");
        assert_eq!(decode_entities("&amp;lt; &amp;aacute; a&b; &nada; &shy;"), "&lt; &aacute; a&b; &nada; ");
    }
}
