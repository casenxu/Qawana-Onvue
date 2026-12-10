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

/// Verifica el token de sesión de examen de la app de escritorio.
pub fn sesion_examen(cfg: &Config, token: &str, now: i64) -> Result<ExamSessionClaims, ApiError> {
    qawana_license::verify_exam_session(token, |kid| cfg.saas_key(kid), now).map_err(token_error)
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
