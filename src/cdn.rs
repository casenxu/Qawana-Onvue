//! URL firmadas de Cloud CDN con `URLPrefix`.
//!
//! Se firma la carpeta de la grabación, así el reproductor puede pedir el MP4
//! por rangos y las miniaturas con la misma firma. La firma es HMAC-SHA1 sobre
//! `URLPrefix=…&Expires=…&KeyName=…` con la clave del backend bucket, en
//! base64url con relleno (como el ejemplo oficial de Google).
//! <https://cloud.google.com/cdn/docs/using-signed-urls>

use base64::engine::general_purpose::URL_SAFE;
use base64::Engine;
use hmac::{Hmac, Mac};
use sha1::Sha1;

/// Parámetros de firma que se agregan a cualquier URL bajo `prefijo`.
pub fn firma_prefijo(prefijo: &str, key_name: &str, key: &[u8], expires: i64) -> String {
    let a_firmar = format!(
        "URLPrefix={}&Expires={expires}&KeyName={key_name}",
        URL_SAFE.encode(prefijo)
    );
    let mut mac = Hmac::<Sha1>::new_from_slice(key).expect("HMAC acepta cualquier largo");
    mac.update(a_firmar.as_bytes());
    format!("{a_firmar}&Signature={}", URL_SAFE.encode(mac.finalize().into_bytes()))
}

/// URL de un objeto bajo el prefijo firmado. `extra` son parámetros previos
/// (por ejemplo `response-content-disposition`), ya codificados.
pub fn url(cdn: &str, objeto: &str, firma: &str, extra: Option<&str>) -> String {
    let base = format!("{cdn}/{}", crate::gcs::uri_encode(objeto, true));
    match extra {
        Some(e) => format!("{base}?{e}&{firma}"),
        None => format!("{base}?{firma}"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn firma_con_prefijo() {
        // Vector calculado aparte con hmac/hashlib de Python, como el ejemplo
        // `sign_url_prefix` de la documentación de Cloud CDN.
        let key = crate::config::decode_cdn_key("nZtRohdNF9m3cKM24IcK4w==").unwrap();
        let f = firma_prefijo("https://media.example.com/segments/", "my-key", &key, 1_549_751_401);
        assert!(f.starts_with(
            "URLPrefix=aHR0cHM6Ly9tZWRpYS5leGFtcGxlLmNvbS9zZWdtZW50cy8=&Expires=1549751401&KeyName=my-key&Signature="
        ));
        assert!(f.ends_with("&Signature=yUNub7seJufRsNjiNYiFpgSfKu4="));
    }

    #[test]
    fn url_con_parametro_extra() {
        let u = url(
            "https://video.qawana.app",
            "a b/final.mp4",
            "URLPrefix=x",
            Some("response-content-disposition=y"),
        );
        assert_eq!(
            u,
            "https://video.qawana.app/a%20b/final.mp4?response-content-disposition=y&URLPrefix=x"
        );
    }
}
