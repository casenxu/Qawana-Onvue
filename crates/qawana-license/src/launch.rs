//! Lanzamiento de un examen desde Moodle: código corto y enlace `qawana://`.
//!
//! * **Código** `QW-XXXX-XXXX`: 8 caracteres en base32 de Crockford (40 bits).
//!   Lo muestra el plugin por si el navegador no abre la app; el estudiante lo
//!   escribe en la app. Al leerlo se perdonan minúsculas, espacios, guiones,
//!   `O→0`, `I/L→1` y la falta del prefijo `QW`.
//! * **Enlace** `qawana://launch?token=qw1…` (o `?code=QW-…`): lo abre el
//!   navegador y macOS se lo entrega a la app.
//!
//! Ver `docs/diseno-inicio-examen.md`.

/// Alfabeto base32 de Crockford: sin `I`, `L`, `O` ni `U`.
pub const CODE_ALPHABET: &[u8; 32] = b"0123456789ABCDEFGHJKMNPQRSTVWXYZ";

/// Prefijo visible del código.
pub const CODE_PREFIX: &str = "QW";

/// Caracteres significativos del código (sin prefijo ni guiones).
pub const CODE_LEN: usize = 8;

/// Esquema del enlace profundo que registra la app.
pub const SCHEME: &str = "qawana";

/// Longitud máxima aceptada para un enlace (los tokens rondan 600 bytes).
pub const MAX_URL_LEN: usize = 4096;

/// Convierte 5 bytes aleatorios (40 bits) en un código `QW-XXXX-XXXX`.
pub fn code_from_bytes(bytes: [u8; 5]) -> String {
    let mut n: u64 = 0;
    for b in bytes {
        n = (n << 8) | u64::from(b);
    }
    let chars: Vec<char> = (0..CODE_LEN)
        .rev()
        .map(|i| CODE_ALPHABET[((n >> (i * 5)) & 31) as usize] as char)
        .collect();
    let s: String = chars.into_iter().collect();
    format!("{CODE_PREFIX}-{}-{}", &s[..4], &s[4..])
}

/// Lleva lo que escribió el estudiante a la forma canónica `QW-XXXX-XXXX`.
/// Devuelve `None` si no puede ser un código.
pub fn normalize_code(input: &str) -> Option<String> {
    let mut s: String = input
        .chars()
        .filter(|c| !c.is_whitespace() && *c != '-' && *c != '_')
        .map(|c| c.to_ascii_uppercase())
        .collect();
    if s.len() == CODE_LEN + CODE_PREFIX.len() && s.starts_with(CODE_PREFIX) {
        s.drain(..CODE_PREFIX.len());
    }
    if s.len() != CODE_LEN {
        return None;
    }
    let mut out = String::with_capacity(CODE_LEN);
    for c in s.chars() {
        let c = match c {
            'O' => '0',
            'I' | 'L' => '1',
            c => c,
        };
        if !c.is_ascii() || !CODE_ALPHABET.contains(&(c as u8)) {
            return None;
        }
        out.push(c);
    }
    Some(format!("{CODE_PREFIX}-{}-{}", &out[..4], &out[4..]))
}

/// Lo que trae un enlace `qawana://launch`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DeepLink {
    /// Token de lanzamiento firmado (`qw1.…`), sin verificar todavía.
    Token(String),
    /// Código corto ya normalizado.
    Code(String),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DeepLinkError {
    TooLong,
    WrongScheme,
    UnknownAction,
    MissingCredential,
    BadToken,
    BadCode,
}

impl std::fmt::Display for DeepLinkError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let msg = match self {
            Self::TooLong => "enlace demasiado largo",
            Self::WrongScheme => "el enlace no es qawana://",
            Self::UnknownAction => "acción desconocida en el enlace",
            Self::MissingCredential => "el enlace no trae token ni código",
            Self::BadToken => "token de lanzamiento mal formado",
            Self::BadCode => "código de lanzamiento mal formado",
        };
        f.write_str(msg)
    }
}

impl std::error::Error for DeepLinkError {}

/// Interpreta un enlace `qawana://launch?token=…` o `qawana://launch?code=…`.
///
/// Sólo valida la forma; la firma y el consumo único los decide el SaaS.
pub fn parse_deep_link(url: &str) -> Result<DeepLink, DeepLinkError> {
    if url.len() > MAX_URL_LEN {
        return Err(DeepLinkError::TooLong);
    }
    let rest = url
        .strip_prefix(SCHEME)
        .and_then(|r| r.strip_prefix(':'))
        .ok_or(DeepLinkError::WrongScheme)?;
    let rest = rest.strip_prefix("//").unwrap_or(rest);
    let rest = rest.split('#').next().unwrap_or_default();
    let (path, query) = rest.split_once('?').unwrap_or((rest, ""));
    if !path.trim_end_matches('/').eq_ignore_ascii_case("launch") {
        return Err(DeepLinkError::UnknownAction);
    }

    let mut token = None;
    let mut code = None;
    for pair in query.split('&').filter(|p| !p.is_empty()) {
        let (k, v) = pair.split_once('=').unwrap_or((pair, ""));
        let v = percent_decode(v).ok_or(DeepLinkError::MissingCredential)?;
        match k {
            "token" => token = Some(v),
            "code" => code = Some(v),
            _ => {} // parámetros desconocidos: se ignoran (compatibilidad futura)
        }
    }
    if let Some(t) = token {
        if is_token_shape(&t) {
            return Ok(DeepLink::Token(t));
        }
        return Err(DeepLinkError::BadToken);
    }
    if let Some(c) = code {
        return normalize_code(&c).map(DeepLink::Code).ok_or(DeepLinkError::BadCode);
    }
    Err(DeepLinkError::MissingCredential)
}

/// `qw1.<b64url>.<b64url>` con caracteres válidos (no verifica la firma).
pub fn is_token_shape(t: &str) -> bool {
    let parts: Vec<&str> = t.split('.').collect();
    parts.len() == 3
        && parts[0] == crate::PREFIX
        && parts[1..].iter().all(|p| {
            !p.is_empty() && p.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
        })
}

fn percent_decode(s: &str) -> Option<String> {
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        match bytes[i] {
            b'%' => {
                let hex = s.get(i + 1..i + 3)?;
                out.push(u8::from_str_radix(hex, 16).ok()?);
                i += 3;
            }
            b'+' => {
                out.push(b' ');
                i += 1;
            }
            b => {
                out.push(b);
                i += 1;
            }
        }
    }
    String::from_utf8(out).ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn codigo_tiene_formato_y_vuelve_igual() {
        let c = code_from_bytes([0xde, 0xad, 0xbe, 0xef, 0x01]);
        assert_eq!(c.len(), "QW-XXXX-XXXX".len());
        assert!(c.starts_with("QW-"));
        assert_eq!(normalize_code(&c).as_deref(), Some(c.as_str()));
        assert_eq!(code_from_bytes([0; 5]), "QW-0000-0000");
        assert_eq!(code_from_bytes([0xff; 5]), "QW-ZZZZ-ZZZZ");
    }

    #[test]
    fn codigo_perdona_errores_de_escritura() {
        let canon = Some("QW-7Q4M-2PX1".to_string());
        assert_eq!(normalize_code("QW-7Q4M-2PX1"), canon);
        assert_eq!(normalize_code("qw 7q4m 2pxl"), canon); // l → 1
        assert_eq!(normalize_code("7Q4M2PXI"), canon); // sin prefijo, I → 1
        assert_eq!(normalize_code(" qw7q4m-2px1 "), canon);
        assert_eq!(normalize_code("QW-0O00-0000").as_deref(), Some("QW-0000-0000"));
    }

    #[test]
    fn codigo_rechaza_basura() {
        assert_eq!(normalize_code(""), None);
        assert_eq!(normalize_code("QW-7Q4M"), None);
        assert_eq!(normalize_code("QW-7Q4M-2PX1-9"), None);
        assert_eq!(normalize_code("QW-7Q4M-2PXU"), None); // U no está en el alfabeto
        assert_eq!(normalize_code("QW-7Q4M-2PXñ"), None);
    }

    const TOKEN: &str = "qw1.eyJ0eXAiOiJsYXVuY2gifQ.c2lnbmF0dXJh";

    #[test]
    fn enlace_con_token() {
        let url = format!("qawana://launch?token={TOKEN}");
        assert_eq!(parse_deep_link(&url), Ok(DeepLink::Token(TOKEN.into())));
        let url = format!("qawana://launch/?v=2&token={TOKEN}#x");
        assert_eq!(parse_deep_link(&url), Ok(DeepLink::Token(TOKEN.into())));
    }

    #[test]
    fn enlace_con_codigo() {
        assert_eq!(
            parse_deep_link("qawana://launch?code=qw-7q4m-2px1"),
            Ok(DeepLink::Code("QW-7Q4M-2PX1".into()))
        );
        assert_eq!(
            parse_deep_link("qawana://launch?code=QW%2D7Q4M%2D2PX1"),
            Ok(DeepLink::Code("QW-7Q4M-2PX1".into()))
        );
    }

    #[test]
    fn enlaces_invalidos() {
        use DeepLinkError::*;
        assert_eq!(parse_deep_link("https://launch?token=x"), Err(WrongScheme));
        assert_eq!(parse_deep_link("qawanax://launch?token=x"), Err(WrongScheme));
        assert_eq!(parse_deep_link("qawana://exam?token=x"), Err(UnknownAction));
        assert_eq!(parse_deep_link("qawana://launch"), Err(MissingCredential));
        assert_eq!(parse_deep_link("qawana://launch?token=qw1.a.b.c"), Err(BadToken));
        assert_eq!(parse_deep_link("qawana://launch?token=qw1.a%3Cb.c"), Err(BadToken));
        assert_eq!(parse_deep_link("qawana://launch?code=hola"), Err(BadCode));
        let largo = format!("qawana://launch?token={}", "a".repeat(MAX_URL_LEN));
        assert_eq!(parse_deep_link(&largo), Err(TooLong));
    }
}
