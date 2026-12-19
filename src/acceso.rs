//! Confianza: el servicio no tiene cuentas propias.
//!
//! * La app de escritorio se presenta con su token `qw1` `exam_session` del SaaS.
//! * El teléfono usa el token de grabación que recibe al canjear el QR.
//! * Para ver o descargar, Moodle (o el panel) pide al SaaS un token `qw1`
//!   `recording_access` de 60 s y un solo uso; aquí sólo se verifica.
//!   El endpoint del SaaS está descrito en `docs/token-acceso-saas.md`.

use axum::http::HeaderMap;
use qawana_license::{ExamSessionClaims, TokenError};
use serde::{Deserialize, Serialize};

use crate::config::Config;
use crate::error::ApiError;

pub const TYP_RECORDING_ACCESS: &str = "recording_access";
/// Vida máxima aceptada de un token de acceso, aunque el SaaS firme más.
pub const ACCESS_MAX_TTL_SECS: i64 = 120;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Accion {
    View,
    Download,
}

impl Accion {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::View => "view",
            Self::Download => "download",
        }
    }
}

/// Qué grabación del intento: la del teléfono (segunda cámara) o la del computador
/// (perfil Laboratorio). Los tokens anteriores no la traen: son del teléfono.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Fuente {
    #[default]
    Phone,
    Desktop,
}

impl Fuente {
    /// Valor de la columna `grabaciones.fuente`.
    pub fn columna(self) -> &'static str {
        match self {
            Self::Phone => crate::grabacion::FUENTE_TELEFONO,
            Self::Desktop => crate::grabacion::FUENTE_ESCRITORIO,
        }
    }
    pub fn es_default(&self) -> bool {
        *self == Self::Phone
    }
}

/// Claims del token de vista/descarga que firma el SaaS.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RecordingAccessClaims {
    pub typ: String, // "recording_access"
    pub kid: String,
    /// Un solo uso: el servicio guarda los `jti` consumidos.
    pub jti: String,
    /// URL pública del servicio de grabaciones (evita reutilizarlo en otro servicio).
    pub aud: String,
    pub site_id: String,
    pub institution_id: String,
    pub attempt_id: i64,
    /// Quién mira o descarga (id de Moodle; 0 si viene del panel, ver `panel_user`).
    pub moodle_user_id: i64,
    /// Id del usuario del panel cuando el permiso viene del panel del SaaS.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub panel_user: Option<String>,
    pub action: Accion,
    #[serde(default, skip_serializing_if = "Fuente::es_default")]
    pub source: Fuente,
    pub iat: i64,
    pub exp: i64,
}

fn token_error(e: TokenError) -> ApiError {
    match e {
        TokenError::Expired => ApiError::new(axum::http::StatusCode::UNAUTHORIZED, "token_expired", "token vencido"),
        _ => ApiError::unauthorized(),
    }
}

/// Saca el token de `Authorization: Bearer …`.
pub fn bearer(headers: &HeaderMap) -> Result<&str, ApiError> {
    headers
        .get(axum::http::header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.strip_prefix("Bearer "))
        .map(str::trim)
        .filter(|t| !t.is_empty())
        .ok_or_else(ApiError::unauthorized)
}

/// Token `exam_session` con los ids del intento que el SaaS agrega desde el 2026-12-10
/// (opcionales: los tokens anteriores no los traen).
#[derive(Debug, Deserialize)]
pub struct SesionExamen {
    #[serde(flatten)]
    pub base: ExamSessionClaims,
    #[serde(default)]
    pub cmid: Option<i64>,
    #[serde(default)]
    pub attempt_id: Option<i64>,
}

impl std::ops::Deref for SesionExamen {
    type Target = ExamSessionClaims;
    fn deref(&self) -> &ExamSessionClaims {
        &self.base
    }
}

/// Verifica el token de sesión de examen de la app de escritorio.
pub fn sesion_examen(cfg: &Config, token: &str, now: i64) -> Result<SesionExamen, ApiError> {
    qawana_license::verify_typed(token, qawana_license::TYP_EXAM_SESSION, |kid| cfg.saas_key(kid), now)
        .map_err(token_error)
}

/// `cmid` e `attempt_id` del intento. Mandan los del token firmado; si no los trae, los de
/// `attempt_url`; la app sólo completa lo que falte, y lo que mande tiene que coincidir con lo
/// firmado. `cmid` es obligatorio; `attempt_id` puede faltar (la app empareja el teléfono antes
/// de crear el intento y lo fija después).
pub fn intento_de_sesion(
    s: &SesionExamen,
    cmid_app: Option<i64>,
    attempt_app: Option<i64>,
) -> Result<(i64, Option<i64>), ApiError> {
    let (attempt_url, cmid_url) = ids_de_attempt_url(&s.attempt_url);
    if (s.cmid.is_some() && cmid_url.is_some() && s.cmid != cmid_url)
        || (s.attempt_id.is_some() && attempt_url.is_some() && s.attempt_id != attempt_url)
    {
        return Err(ApiError::forbidden("el token no coincide con la URL del intento"));
    }
    let elegir = |firmado: Option<i64>, app: Option<i64>| -> Result<Option<i64>, ApiError> {
        if matches!((firmado, app), (Some(f), Some(a)) if f != a) {
            return Err(ApiError::forbidden("el intento no coincide con la sesión de examen"));
        }
        match firmado.or(app) {
            Some(v) if v <= 0 => Err(ApiError::bad_request("cmid y attempt_id deben ser positivos")),
            v => Ok(v),
        }
    };
    let cmid = elegir(s.cmid.or(cmid_url), cmid_app)?.ok_or_else(|| ApiError::bad_request("falta cmid"))?;
    Ok((cmid, elegir(s.attempt_id.or(attempt_url), attempt_app)?))
}

/// Verifica un token de vista/descarga (firma, tipo, vigencia, audiencia y acción).
/// El consumo del `jti` se hace después, en la base.
pub fn token_acceso(cfg: &Config, token: &str, accion: Accion, now: i64) -> Result<RecordingAccessClaims, ApiError> {
    let c: RecordingAccessClaims =
        qawana_license::verify_typed(token, TYP_RECORDING_ACCESS, |kid| cfg.saas_key(kid), now).map_err(token_error)?;
    if c.aud.trim_end_matches('/') != cfg.public_url {
        return Err(ApiError::forbidden("el token es para otro servicio"));
    }
    if c.action != accion {
        return Err(ApiError::forbidden("el token no permite esta acción"));
    }
    if c.exp - c.iat > ACCESS_MAX_TTL_SECS || c.iat > now + 30 {
        return Err(ApiError::forbidden("vigencia del token fuera de lo permitido"));
    }
    if c.jti.len() < 16 || c.jti.len() > 128 {
        return Err(ApiError::unauthorized());
    }
    Ok(c)
}

/// Saca `attempt` y `cmid` de `attempt_url` (`…/mod/quiz/attempt.php?attempt=12&cmid=34`).
pub fn ids_de_attempt_url(url: &str) -> (Option<i64>, Option<i64>) {
    let query = url.split_once('?').map_or("", |(_, q)| q);
    let query = query.split('#').next().unwrap_or("");
    let mut attempt = None;
    let mut cmid = None;
    for par in query.split('&') {
        if let Some((k, v)) = par.split_once('=') {
            match k {
                "attempt" => attempt = v.parse().ok(),
                "cmid" => cmid = v.parse().ok(),
                _ => {}
            }
        }
    }
    (attempt, cmid)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sesion(url: &str, cmid: Option<i64>, attempt_id: Option<i64>) -> SesionExamen {
        SesionExamen {
            base: ExamSessionClaims {
                typ: "exam_session".into(),
                kid: "k".into(),
                session_id: "s".into(),
                institution_id: "i".into(),
                site_id: "x".into(),
                moodle_user_id: 1,
                quiz_id: 2,
                attempt_url: url.into(),
                iat: 0,
                exp: 1,
            },
            cmid,
            attempt_id,
        }
    }

    #[test]
    fn el_intento_sale_del_token_y_la_app_solo_completa() {
        let sin_ids = "https://m/mod/quiz/view.php";
        // Token nuevo: manda el token; la app puede omitirlos o repetirlos.
        let s = sesion(sin_ids, Some(31), Some(900));
        assert_eq!(intento_de_sesion(&s, None, None).unwrap(), (31, Some(900)));
        assert_eq!(intento_de_sesion(&s, Some(31), Some(900)).unwrap(), (31, Some(900)));
        assert!(intento_de_sesion(&s, Some(31), Some(901)).is_err());
        assert!(intento_de_sesion(&s, Some(32), None).is_err());
        // Token viejo con la URL del intento.
        let s = sesion("https://m/mod/quiz/attempt.php?attempt=5&cmid=6", None, None);
        assert_eq!(intento_de_sesion(&s, None, None).unwrap(), (6, Some(5)));
        assert!(intento_de_sesion(&s, Some(6), Some(4)).is_err());
        // Token viejo sin ids: sólo la app.
        let s = sesion(sin_ids, None, None);
        assert_eq!(intento_de_sesion(&s, Some(6), Some(5)).unwrap(), (6, Some(5)));
        // Sin intento todavía: se empareja igual; sin cmid, no.
        assert_eq!(intento_de_sesion(&s, Some(6), None).unwrap(), (6, None));
        assert!(intento_de_sesion(&s, None, Some(5)).is_err());
        assert!(intento_de_sesion(&s, Some(0), Some(5)).is_err());
        // El token contradice su propia URL.
        let s = sesion("https://m/mod/quiz/attempt.php?attempt=5&cmid=6", Some(6), Some(7));
        assert!(intento_de_sesion(&s, None, None).is_err());
    }

    #[test]
    fn lee_ids_de_la_url_del_intento() {
        assert_eq!(
            ids_de_attempt_url("https://espe.qawana.app/mod/quiz/attempt.php?attempt=12&cmid=34#q1"),
            (Some(12), Some(34))
        );
        assert_eq!(
            ids_de_attempt_url("https://espe.qawana.app/mod/quiz/view.php"),
            (None, None)
        );
    }
}
