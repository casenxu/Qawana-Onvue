//! Cloud Storage: URL firmadas V4 sin archivo de clave y operaciones del bucket.
//!
//! La VM corre con la cuenta `onvue-app` (sin clave JSON). Para firmar se usa
//! la API IAM Credentials `signBlob` con el token de la cuenta que da el
//! servidor de metadatos; la cuenta tiene `roles/iam.serviceAccountTokenCreator`
//! sobre sí misma. La región va fija (`us-east4`): la cuenta no tiene
//! `storage.buckets.get` y no puede averiguarla.

use std::path::Path;
use std::sync::Arc;

use async_trait::async_trait;
use base64::engine::general_purpose::STANDARD;
use base64::Engine;
use sha2::{Digest, Sha256};
use tokio::sync::Mutex;

const METADATA: &str = "http://metadata.google.internal/computeMetadata/v1/instance/service-accounts/default";
const HOST: &str = "storage.googleapis.com";

pub type Error = String;

/// URL firmada para que el teléfono suba una parte con `PUT`.
#[derive(Debug, Clone, serde::Serialize)]
pub struct UrlSubida {
    pub url: String,
    pub method: &'static str,
    /// Cabeceras que el teléfono debe enviar tal cual (van firmadas).
    pub headers: std::collections::BTreeMap<String, String>,
    pub expires_at: i64,
}

/// Operaciones del bucket que usa el servicio. En pruebas se reemplaza por una
/// carpeta local.
#[async_trait]
pub trait Almacen: Send + Sync {
    async fn firmar_put(
        &self,
        objeto: &str,
        tipo: &str,
        max_bytes: i64,
        ttl: i64,
        now: i64,
    ) -> Result<UrlSubida, Error>;
    /// Tamaño del objeto, o `None` si no existe.
    async fn tamano(&self, objeto: &str) -> Result<Option<i64>, Error>;
    async fn descargar(&self, objeto: &str, destino: &Path) -> Result<(), Error>;
    async fn subir(&self, origen: &Path, objeto: &str, tipo: &str) -> Result<(), Error>;
    /// Borra un objeto; si no existe, no es error.
    async fn borrar(&self, objeto: &str) -> Result<(), Error>;
}

/// Firma bytes con la clave de la cuenta de servicio.
#[async_trait]
pub trait Firmador: Send + Sync {
    async fn email(&self) -> Result<String, Error>;
    async fn firmar(&self, datos: &[u8]) -> Result<Vec<u8>, Error>;
}

// ---------------------------------------------------------------------------
// Firma V4 (función pura, probada sin red)
// ---------------------------------------------------------------------------

/// Codificación de URI de la firma V4: todo menos `A-Za-z0-9-._~` (y `/` en la ruta).
pub fn uri_encode(s: &str, keep_slash: bool) -> String {
    let mut out = String::with_capacity(s.len());
    for b in s.bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'.' | b'_' | b'~' => out.push(b as char),
            b'/' if keep_slash => out.push('/'),
            _ => out.push_str(&format!("%{b:02X}")),
        }
    }
    out
}

pub fn fecha_v4(now: i64) -> (String, String) {
    let t = time::OffsetDateTime::from_unix_timestamp(now).expect("hora válida");
    let dt = t
        .format(time::macros::format_description!(
            "[year][month][day]T[hour][minute][second]Z"
        ))
        .expect("formato");
    (dt[..8].to_string(), dt)
}

/// Piezas de una firma V4: la petición canónica, el texto a firmar y la query.
pub struct PeticionV4 {
    pub canonical_request: String,
    pub string_to_sign: String,
    pub query: String,
    pub path: String,
}

#[allow(clippy::too_many_arguments)]
pub fn peticion_v4(
    metodo: &str,
    bucket: &str,
    objeto: &str,
    region: &str,
    email: &str,
    cabeceras: &std::collections::BTreeMap<String, String>,
    ttl: i64,
    now: i64,
) -> PeticionV4 {
    let (fecha, fecha_hora) = fecha_v4(now);
    let scope = format!("{fecha}/{region}/storage/goog4_request");
    let mut headers = cabeceras.clone();
    headers.insert("host".into(), HOST.into());
    let signed_headers = headers.keys().cloned().collect::<Vec<_>>().join(";");
    let canonical_headers: String = headers.iter().map(|(k, v)| format!("{k}:{}\n", v.trim())).collect();

    let mut params = [
        ("X-Goog-Algorithm", "GOOG4-RSA-SHA256".to_string()),
        ("X-Goog-Credential", format!("{email}/{scope}")),
        ("X-Goog-Date", fecha_hora.clone()),
        ("X-Goog-Expires", ttl.to_string()),
        ("X-Goog-SignedHeaders", signed_headers.clone()),
    ];
    params.sort_by(|a, b| a.0.cmp(b.0));
    let query = params
        .iter()
        .map(|(k, v)| format!("{}={}", uri_encode(k, false), uri_encode(v, false)))
        .collect::<Vec<_>>()
        .join("&");
    let path = format!("/{bucket}/{}", uri_encode(objeto, true));
    let canonical_request =
        format!("{metodo}\n{path}\n{query}\n{canonical_headers}\n{signed_headers}\nUNSIGNED-PAYLOAD");
    let string_to_sign = format!(
        "GOOG4-RSA-SHA256\n{fecha_hora}\n{scope}\n{}",
        hex::encode(Sha256::digest(canonical_request.as_bytes()))
    );
    PeticionV4 {
        canonical_request,
        string_to_sign,
        query,
        path,
    }
}

/// URL firmada V4 para `PUT` de una parte, limitada a su tipo y tamaño máximo.
#[allow(clippy::too_many_arguments)]
pub async fn url_put_v4(
    firmador: &dyn Firmador,
    bucket: &str,
    region: &str,
    objeto: &str,
    tipo: &str,
    max_bytes: i64,
    ttl: i64,
    now: i64,
) -> Result<UrlSubida, Error> {
    let email = firmador.email().await?;
    let mut headers = std::collections::BTreeMap::new();
    headers.insert("content-type".to_string(), tipo.to_string());
    headers.insert("x-goog-content-length-range".to_string(), format!("0,{max_bytes}"));
    let p = peticion_v4("PUT", bucket, objeto, region, &email, &headers, ttl, now);
    let firma = firmador.firmar(p.string_to_sign.as_bytes()).await?;
    Ok(UrlSubida {
        url: format!(
            "https://{HOST}{}?{}&X-Goog-Signature={}",
            p.path,
            p.query,
            hex::encode(firma)
        ),
        method: "PUT",
        headers,
        expires_at: now + ttl,
    })
}

// ---------------------------------------------------------------------------
// Implementación real: metadatos + IAM Credentials + API JSON de Storage
// ---------------------------------------------------------------------------

#[derive(Clone)]
struct TokenCache {
    token: String,
    vence: std::time::Instant,
}

/// Cuenta de servicio de la VM (servidor de metadatos).
pub struct CuentaVm {
    http: reqwest::Client,
    cache: Mutex<Option<TokenCache>>,
    email: Mutex<Option<String>>,
}

impl CuentaVm {
    pub fn new(http: reqwest::Client) -> Self {
        Self {
            http,
            cache: Mutex::new(None),
            email: Mutex::new(None),
        }
    }

    pub async fn token(&self) -> Result<String, Error> {
        let mut cache = self.cache.lock().await;
        if let Some(c) = cache.as_ref() {
            if c.vence > std::time::Instant::now() {
                return Ok(c.token.clone());
            }
        }
        #[derive(serde::Deserialize)]
        struct T {
            access_token: String,
            expires_in: u64,
        }
        let t: T = self
            .http
            .get(format!("{METADATA}/token"))
            .header("Metadata-Flavor", "Google")
            .send()
            .await
            .and_then(|r| r.error_for_status())
            .map_err(|e| format!("metadatos (token): {e}"))?
            .json()
            .await
            .map_err(|e| format!("metadatos (token): {e}"))?;
        let vence = std::time::Instant::now() + std::time::Duration::from_secs(t.expires_in.saturating_sub(60));
        *cache = Some(TokenCache {
            token: t.access_token.clone(),
            vence,
        });
        Ok(t.access_token)
    }
}

#[async_trait]
impl Firmador for CuentaVm {
    async fn email(&self) -> Result<String, Error> {
        let mut email = self.email.lock().await;
        if let Some(e) = email.as_ref() {
            return Ok(e.clone());
        }
        let e = self
            .http
            .get(format!("{METADATA}/email"))
            .header("Metadata-Flavor", "Google")
            .send()
            .await
            .and_then(|r| r.error_for_status())
            .map_err(|e| format!("metadatos (email): {e}"))?
            .text()
            .await
            .map_err(|e| format!("metadatos (email): {e}"))?;
        *email = Some(e.trim().to_string());
        Ok(e.trim().to_string())
    }

    async fn firmar(&self, datos: &[u8]) -> Result<Vec<u8>, Error> {
        let email = self.email().await?;
        let token = self.token().await?;
        #[derive(serde::Deserialize)]
        #[serde(rename_all = "camelCase")]
        struct R {
            signed_blob: String,
        }
        let r = self
            .http
            .post(format!(
                "https://iamcredentials.googleapis.com/v1/projects/-/serviceAccounts/{email}:signBlob"
            ))
            .bearer_auth(token)
            .json(&serde_json::json!({ "payload": STANDARD.encode(datos) }))
            .send()
            .await
            .map_err(|e| format!("signBlob: {e}"))?;
        if !r.status().is_success() {
            let status = r.status();
            let body = r.text().await.unwrap_or_default();
            return Err(format!("signBlob {status}: {body}"));
        }
        let r: R = r.json().await.map_err(|e| format!("signBlob: {e}"))?;
        STANDARD.decode(r.signed_blob).map_err(|e| format!("signBlob: {e}"))
    }
}

/// Bucket de Cloud Storage con la cuenta de la VM.
pub struct Gcs {
    pub bucket: String,
    pub region: String,
    http: reqwest::Client,
    cuenta: Arc<CuentaVm>,
}

impl Gcs {
    pub fn new(bucket: String, region: String) -> Self {
        let http = reqwest::Client::builder()
            .timeout(std::time::Duration::from_secs(600))
            .build()
            .expect("cliente HTTP");
        let cuenta = Arc::new(CuentaVm::new(http.clone()));
        Self {
            bucket,
            region,
            http,
            cuenta,
        }
    }

    fn url_objeto(&self, objeto: &str) -> String {
        format!(
            "https://{HOST}/storage/v1/b/{}/o/{}",
            self.bucket,
            uri_encode(objeto, false)
        )
    }
}

#[async_trait]
impl Almacen for Gcs {
    async fn firmar_put(
        &self,
        objeto: &str,
        tipo: &str,
        max_bytes: i64,
        ttl: i64,
        now: i64,
    ) -> Result<UrlSubida, Error> {
        url_put_v4(
            self.cuenta.as_ref(),
            &self.bucket,
            &self.region,
            objeto,
            tipo,
            max_bytes,
            ttl,
            now,
        )
        .await
    }

    async fn tamano(&self, objeto: &str) -> Result<Option<i64>, Error> {
        let r = self
            .http
            .get(self.url_objeto(objeto))
            .query(&[("fields", "size")])
            .bearer_auth(self.cuenta.token().await?)
            .send()
            .await
            .map_err(|e| format!("metadatos de {objeto}: {e}"))?;
        if r.status() == reqwest::StatusCode::NOT_FOUND {
            return Ok(None);
        }
        let r = r
            .error_for_status()
            .map_err(|e| format!("metadatos de {objeto}: {e}"))?;
        #[derive(serde::Deserialize)]
        struct M {
            size: String,
        }
        let m: M = r.json().await.map_err(|e| format!("metadatos de {objeto}: {e}"))?;
        Ok(m.size.parse().ok())
    }

    async fn descargar(&self, objeto: &str, destino: &Path) -> Result<(), Error> {
        use tokio::io::AsyncWriteExt;
        let mut r = self
            .http
            .get(self.url_objeto(objeto))
            .query(&[("alt", "media")])
            .bearer_auth(self.cuenta.token().await?)
            .send()
            .await
            .and_then(|r| r.error_for_status())
            .map_err(|e| format!("descargar {objeto}: {e}"))?;
        let mut f = tokio::fs::File::create(destino)
            .await
            .map_err(|e| format!("crear {destino:?}: {e}"))?;
        while let Some(chunk) = r.chunk().await.map_err(|e| format!("descargar {objeto}: {e}"))? {
            f.write_all(&chunk)
                .await
                .map_err(|e| format!("escribir {destino:?}: {e}"))?;
        }
        f.flush().await.map_err(|e| format!("escribir {destino:?}: {e}"))
    }

    async fn subir(&self, origen: &Path, objeto: &str, tipo: &str) -> Result<(), Error> {
        let f = tokio::fs::File::open(origen)
            .await
            .map_err(|e| format!("abrir {origen:?}: {e}"))?;
        let len = f.metadata().await.map_err(|e| format!("abrir {origen:?}: {e}"))?.len();
        let body = reqwest::Body::wrap_stream(tokio_util::io::ReaderStream::new(f));
        self.http
            .post(format!("https://{HOST}/upload/storage/v1/b/{}/o", self.bucket))
            .query(&[("uploadType", "media"), ("name", objeto)])
            .bearer_auth(self.cuenta.token().await?)
            .header(reqwest::header::CONTENT_TYPE, tipo)
            .header(reqwest::header::CONTENT_LENGTH, len)
            .body(body)
            .send()
            .await
            .and_then(|r| r.error_for_status())
            .map_err(|e| format!("subir {objeto}: {e}"))?;
        Ok(())
    }

    async fn borrar(&self, objeto: &str) -> Result<(), Error> {
        let r = self
            .http
            .delete(self.url_objeto(objeto))
            .bearer_auth(self.cuenta.token().await?)
            .send()
            .await
            .map_err(|e| format!("borrar {objeto}: {e}"))?;
        if r.status() == reqwest::StatusCode::NOT_FOUND {
            return Ok(());
        }
        r.error_for_status().map_err(|e| format!("borrar {objeto}: {e}"))?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct FirmadorFijo;

    #[async_trait]
    impl Firmador for FirmadorFijo {
        async fn email(&self) -> Result<String, Error> {
            Ok("onvue-app@exdu-qawana.iam.gserviceaccount.com".into())
        }
        async fn firmar(&self, datos: &[u8]) -> Result<Vec<u8>, Error> {
            Ok(Sha256::digest(datos).to_vec())
        }
    }

    #[test]
    fn codifica_como_v4() {
        assert_eq!(uri_encode("a b/c+d~é", true), "a%20b/c%2Bd~%C3%A9");
        assert_eq!(uri_encode("a/b", false), "a%2Fb");
    }

    #[test]
    fn fecha_en_formato_v4() {
        assert_eq!(fecha_v4(1_765_376_400), ("20251210".into(), "20251210T142000Z".into()));
    }

    #[test]
    fn peticion_canonica_v4() {
        let mut h = std::collections::BTreeMap::new();
        h.insert("content-type".into(), "video/mp4".into());
        h.insert("x-goog-content-length-range".into(), "0,1000".into());
        let p = peticion_v4(
            "PUT",
            "qawana-onvue-grabaciones",
            "sitios/s1/partes/000001.mp4",
            "us-east4",
            "onvue-app@exdu-qawana.iam.gserviceaccount.com",
            &h,
            120,
            1_765_376_400,
        );
        let esperado = "PUT\n\
/qawana-onvue-grabaciones/sitios/s1/partes/000001.mp4\n\
X-Goog-Algorithm=GOOG4-RSA-SHA256&X-Goog-Credential=onvue-app%40exdu-qawana.iam.gserviceaccount.com%2F20251210%2Fus-east4%2Fstorage%2Fgoog4_request&X-Goog-Date=20251210T142000Z&X-Goog-Expires=120&X-Goog-SignedHeaders=content-type%3Bhost%3Bx-goog-content-length-range\n\
content-type:video/mp4\n\
host:storage.googleapis.com\n\
x-goog-content-length-range:0,1000\n\
\n\
content-type;host;x-goog-content-length-range\n\
UNSIGNED-PAYLOAD";
        assert_eq!(p.canonical_request, esperado);
        assert!(p
            .string_to_sign
            .starts_with("GOOG4-RSA-SHA256\n20251210T142000Z\n20251210/us-east4/storage/goog4_request\n"));
    }

    #[tokio::test]
    async fn url_put_lleva_firma_hex() {
        let u = url_put_v4(
            &FirmadorFijo,
            "b",
            "us-east4",
            "x/1.mp4",
            "video/mp4",
            10,
            120,
            1_765_376_400,
        )
        .await
        .unwrap();
        assert!(u
            .url
            .starts_with("https://storage.googleapis.com/b/x/1.mp4?X-Goog-Algorithm=GOOG4-RSA-SHA256&"));
        let firma = u.url.rsplit("X-Goog-Signature=").next().unwrap();
        assert_eq!(firma.len(), 64);
        assert_eq!(u.headers["x-goog-content-length-range"], "0,10");
        assert_eq!(u.expires_at, 1_765_376_520);
    }
}
