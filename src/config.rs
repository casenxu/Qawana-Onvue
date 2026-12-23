//! Configuración por variables de entorno (ver `deploy/onvue.env.example`).

use base64::engine::general_purpose::{URL_SAFE, URL_SAFE_NO_PAD};
use base64::Engine;
use ed25519_dalek::VerifyingKey;

#[derive(Clone)]
pub struct Config {
    /// `ONVUE_BIND`: dirección de escucha (detrás de nginx).
    pub bind: String,
    /// `ONVUE_PUBLIC_URL`: URL pública del servicio.
    pub public_url: String,
    /// `ONVUE_MOBILE_URL`: página del teléfono que abre el QR.
    pub mobile_url: String,
    /// `ONVUE_BUCKET`: bucket privado de las grabaciones.
    pub bucket: String,
    /// `ONVUE_BUCKET_REGION`: región del bucket (la firma V4 la necesita).
    pub bucket_region: String,
    /// `ONVUE_CDN_URL`: dominio del balanceador con Cloud CDN.
    pub cdn_url: String,
    /// `ONVUE_CDN_KEY_NAME`: nombre de la clave de URL firmada del CDN.
    pub cdn_key_name: String,
    /// `ONVUE_CDN_KEY`: clave del CDN (16 bytes en base64url, como la da
    /// `gcloud compute backend-buckets add-signed-url-key`). Viene de Secret Manager.
    pub cdn_key: Vec<u8>,
    /// `ONVUE_SAAS_PUBLIC_KEYS`: claves públicas Ed25519 del SaaS en base64url,
    /// separadas por coma (las de `GET /v1/keys`).
    pub saas_keys: Vec<VerifyingKey>,
    /// `ONVUE_WORK_DIR`: carpeta temporal donde se unen las partes.
    pub work_dir: String,
    /// `ONVUE_FFMPEG`: binario de ffmpeg.
    pub ffmpeg: String,
    pub part_seconds: i64,
    /// Tamaño máximo de una parte (10 s a ~500 kbps son ~625 kB; margen amplio).
    pub part_max_bytes: i64,
    pub pairing_ttl_secs: i64,
    pub recording_token_ttl_secs: i64,
    /// `ONVUE_DESKTOP_TOKEN_TTL_SECS`: vida del token de grabación del computador. Más largo que
    /// el del teléfono: si el laboratorio se queda sin internet, la app sube lo pendiente después.
    pub desktop_token_ttl_secs: i64,
    /// `ONVUE_DESKTOP_RETENTION_DAYS`: días que se guarda el video del computador (perfil
    /// Laboratorio). Debe coincidir con la regla de ciclo de vida del bucket.
    pub desktop_retention_days: i32,
    pub upload_url_ttl_secs: i64,
    pub cdn_url_ttl_secs: i64,
    /// Espera tras el cierre para que el teléfono suba lo que falte.
    pub finish_grace_secs: i64,
    /// `ONVUE_IDLE_SECS`: sin partes nuevas en este tiempo, la grabación se cierra sola (la app no
    /// avisó el fin). Si después llega más video, se reabre y se une de nuevo.
    pub idle_secs: i64,
    /// `ONVUE_IDLE_EMPTY_SECS`: lo mismo cuando todavía no llegó ninguna parte (el estudiante
    /// puede seguir en los pasos previos al examen).
    pub idle_empty_secs: i64,
    pub max_confirm_attempts: i32,
    pub max_merge_attempts: i32,
}

impl Config {
    pub fn from_env() -> Self {
        let var = |k: &str| std::env::var(k).ok().filter(|v| !v.trim().is_empty());
        let saas_keys = var("ONVUE_SAAS_PUBLIC_KEYS")
            .expect("ONVUE_SAAS_PUBLIC_KEYS es obligatoria")
            .split(',')
            .map(|k| parse_public_key(k.trim()).expect("ONVUE_SAAS_PUBLIC_KEYS: clave inválida"))
            .collect();
        let cdn_key = decode_cdn_key(&var("ONVUE_CDN_KEY").expect("ONVUE_CDN_KEY es obligatoria"))
            .expect("ONVUE_CDN_KEY debe ser base64url");
        let num = |k: &str, d: i64| var(k).map_or(d, |v| v.parse().unwrap_or_else(|_| panic!("{k} no es un número")));
        Self {
            bind: var("ONVUE_BIND").unwrap_or_else(|| "127.0.0.1:8090".into()),
            public_url: trim(var("ONVUE_PUBLIC_URL").unwrap_or_else(|| "https://onvue.qawana.app".into())),
            mobile_url: trim(
                var("ONVUE_MOBILE_URL").unwrap_or_else(|| "https://mobile.qawana.app/segunda-camara".into()),
            ),
            bucket: var("ONVUE_BUCKET").unwrap_or_else(|| "qawana-onvue-grabaciones".into()),
            bucket_region: var("ONVUE_BUCKET_REGION").unwrap_or_else(|| "us-east4".into()),
            cdn_url: trim(var("ONVUE_CDN_URL").unwrap_or_else(|| "https://video.qawana.app".into())),
            cdn_key_name: var("ONVUE_CDN_KEY_NAME").unwrap_or_else(|| "onvue-key-1".into()),
            cdn_key,
            saas_keys,
            work_dir: var("ONVUE_WORK_DIR").unwrap_or_else(|| "/srv/onvue/trabajo".into()),
            ffmpeg: var("ONVUE_FFMPEG").unwrap_or_else(|| "ffmpeg".into()),
            part_seconds: num("ONVUE_PART_SECONDS", 10),
            part_max_bytes: num("ONVUE_PART_MAX_BYTES", 8 * 1024 * 1024),
            finish_grace_secs: num("ONVUE_FINISH_GRACE_SECS", 120),
            idle_secs: num("ONVUE_IDLE_SECS", 5 * 60),
            idle_empty_secs: num("ONVUE_IDLE_EMPTY_SECS", 15 * 60),
            desktop_token_ttl_secs: num("ONVUE_DESKTOP_TOKEN_TTL_SECS", 12 * 3600),
            desktop_retention_days: num("ONVUE_DESKTOP_RETENTION_DAYS", 30) as i32,
            ..Self::defaults()
        }
    }

    /// Valores por defecto; en pruebas se completan con claves de prueba.
    pub fn defaults() -> Self {
        Self {
            bind: "127.0.0.1:0".into(),
            public_url: "https://onvue.qawana.app".into(),
            mobile_url: "https://mobile.qawana.app/segunda-camara".into(),
            bucket: "qawana-onvue-grabaciones".into(),
            bucket_region: "us-east4".into(),
            cdn_url: "https://video.qawana.app".into(),
            cdn_key_name: "onvue-key-1".into(),
            cdn_key: vec![0; 16],
            saas_keys: vec![],
            work_dir: std::env::temp_dir()
                .join("onvue-trabajo")
                .to_string_lossy()
                .into_owned(),
            ffmpeg: "ffmpeg".into(),
            part_seconds: 10,
            part_max_bytes: 8 * 1024 * 1024,
            pairing_ttl_secs: 15 * 60,
            recording_token_ttl_secs: 6 * 3600,
            desktop_token_ttl_secs: 12 * 3600,
            desktop_retention_days: 30,
            upload_url_ttl_secs: 120,
            cdn_url_ttl_secs: 5 * 60,
            finish_grace_secs: 120,
            idle_secs: 5 * 60,
            idle_empty_secs: 15 * 60,
            max_confirm_attempts: 5,
            max_merge_attempts: 3,
        }
    }

    /// Busca la clave pública del SaaS por su `kid`.
    pub fn saas_key(&self, kid: &str) -> Option<VerifyingKey> {
        self.saas_keys
            .iter()
            .find(|k| qawana_license::key_id(k) == kid)
            .copied()
    }
}

fn trim(s: String) -> String {
    s.trim_end_matches('/').to_string()
}

pub fn parse_public_key(s: &str) -> Option<VerifyingKey> {
    let bytes: [u8; 32] = URL_SAFE_NO_PAD.decode(s.trim_end_matches('=')).ok()?.try_into().ok()?;
    VerifyingKey::from_bytes(&bytes).ok()
}

/// La clave del CDN se acepta con o sin relleno `=`.
pub fn decode_cdn_key(s: &str) -> Option<Vec<u8>> {
    let s = s.trim();
    URL_SAFE
        .decode(s)
        .or_else(|_| URL_SAFE_NO_PAD.decode(s.trim_end_matches('=')))
        .ok()
}
