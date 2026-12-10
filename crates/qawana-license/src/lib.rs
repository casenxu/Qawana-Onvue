//! Tokens firmados de Qawana.
//!
//! El SaaS firma dos tipos de token con una clave Ed25519:
//!
//! * **Licencia** (`typ = "license"`): la recibe el plugin de Moodle al validar
//!   su sitio. Dice qué plan tiene la institución, cuántos estudiantes puede
//!   examinar y hasta cuándo. El plugin la puede verificar sin conexión.
//! * **Sesión de examen** (`typ = "exam_session"`): la recibe la app de
//!   escritorio al canjear un lanzamiento. Ata un intento de Moodle a un
//!   estudiante y a la política de supervisión de ese examen.
//! * **Lanzamiento** (`typ = "launch"`): va en el enlace `qawana://launch` que
//!   el plugin muestra en el cuestionario. Un solo uso, 5 minutos.
//! * **Entrada a Moodle** (`typ = "moodle_entry"`): el plugin lo verifica para
//!   iniciar la sesión del estudiante en el webview de la app. Un solo uso,
//!   60 segundos.
//!
//! El diseño completo está en `docs/diseno-inicio-examen.md`.
//!
//! Formato (deliberadamente simple, verificable en PHP con
//! `sodium_crypto_sign_verify_detached`):
//!
//! ```text
//! qw1.<base64url(JSON de claims)>.<base64url(firma Ed25519)>
//! ```
//!
//! La firma cubre los bytes ASCII de `qw1.<base64url(JSON)>`.
//! Las claves públicas se publican en `GET /v1/keys` (ver `contracts/openapi.yaml`).

use base64::engine::general_purpose::URL_SAFE_NO_PAD as B64;
use base64::Engine;
use ed25519_dalek::{Signature, Signer, SigningKey, Verifier, VerifyingKey};
use serde::{de::DeserializeOwned, Deserialize, Serialize};

pub use ed25519_dalek;

pub mod launch;

/// Prefijo y versión del formato.
pub const PREFIX: &str = "qw1";

/// Claims de una licencia de sitio Moodle.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LicenseClaims {
    pub typ: String, // "license"
    pub kid: String,
    pub institution_id: String,
    pub site_id: String,
    /// URL raíz del Moodle (`$CFG->wwwroot`) al que pertenece la licencia.
    pub site_url: String,
    pub plan: String,
    pub status: LicenseStatus,
    /// Estudiantes distintos que se pueden supervisar por periodo.
    pub seats: u32,
    pub features: Vec<String>,
    /// Segundos Unix.
    pub iat: i64,
    pub exp: i64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LicenseStatus {
    Trial,
    Active,
    PastDue,
    Suspended,
    Cancelled,
}

impl LicenseStatus {
    /// ¿Se puede iniciar un examen supervisado con este estado?
    pub fn allows_exams(self) -> bool {
        matches!(self, Self::Trial | Self::Active | Self::PastDue)
    }
}

/// Claims de una sesión de examen (lo que recibe la app de escritorio).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExamSessionClaims {
    pub typ: String, // "exam_session"
    pub kid: String,
    pub session_id: String,
    pub institution_id: String,
    pub site_id: String,
    /// Id del usuario en Moodle (no se envían nombres ni correos).
    pub moodle_user_id: i64,
    pub quiz_id: i64,
    pub attempt_url: String,
    pub iat: i64,
    pub exp: i64,
}

/// Claims del token de lanzamiento (`qawana://launch?token=…`).
///
/// Identifica plataforma (`site_id`), usuario (`moodle_user_id`) y examen
/// (`quiz_id`/`cmid`). `jti` es el id del lanzamiento: el SaaS lo consume una
/// sola vez.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LaunchClaims {
    pub typ: String, // "launch"
    pub kid: String,
    pub jti: String,
    pub site_id: String,
    pub institution_id: String,
    pub session_id: String,
    pub moodle_user_id: i64,
    pub quiz_id: i64,
    pub cmid: i64,
    pub iat: i64,
    pub exp: i64,
}

/// Claims del token de entrada a Moodle que verifica el plugin (`enter.php`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct EntryClaims {
    pub typ: String, // "moodle_entry"
    pub kid: String,
    pub jti: String,
    /// `wwwroot` exacto del Moodle que debe aceptarlo.
    pub aud: String,
    pub site_id: String,
    pub session_id: String,
    /// Referencia que creó el plugin cuando el estudiante pulsó el botón.
    pub launch_ref: String,
    pub moodle_user_id: i64,
    pub cmid: i64,
    pub quiz_id: i64,
    pub iat: i64,
    pub exp: i64,
}

pub const TYP_LICENSE: &str = "license";
pub const TYP_EXAM_SESSION: &str = "exam_session";
pub const TYP_LAUNCH: &str = "launch";
pub const TYP_ENTRY: &str = "moodle_entry";

#[derive(Debug, PartialEq, Eq)]
pub enum TokenError {
    Malformed,
    BadSignature,
    UnknownKey,
    WrongType,
    Expired,
}

impl std::fmt::Display for TokenError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let msg = match self {
            Self::Malformed => "token mal formado",
            Self::BadSignature => "firma inválida",
            Self::UnknownKey => "clave de firma desconocida",
            Self::WrongType => "tipo de token incorrecto",
            Self::Expired => "token vencido",
        };
        f.write_str(msg)
    }
}

impl std::error::Error for TokenError {}

/// Firma cualquier conjunto de claims serializable.
pub fn sign<C: Serialize>(claims: &C, key: &SigningKey) -> String {
    let payload = B64.encode(serde_json::to_vec(claims).expect("claims serializables"));
    let message = format!("{PREFIX}.{payload}");
    let sig = key.sign(message.as_bytes());
    format!("{message}.{}", B64.encode(sig.to_bytes()))
}

/// Verifica la firma y devuelve los claims, sin mirar `typ` ni `exp`.
/// `keys` resuelve un `kid` a su clave pública.
pub fn verify_raw<C: DeserializeOwned>(
    token: &str,
    keys: impl Fn(&str) -> Option<VerifyingKey>,
) -> Result<C, TokenError> {
    let mut parts = token.split('.');
    let (Some(prefix), Some(payload), Some(sig), None) =
        (parts.next(), parts.next(), parts.next(), parts.next())
    else {
        return Err(TokenError::Malformed);
    };
    if prefix != PREFIX {
        return Err(TokenError::Malformed);
    }
    let json = B64.decode(payload).map_err(|_| TokenError::Malformed)?;
    let sig_bytes: [u8; 64] = B64
        .decode(sig)
        .map_err(|_| TokenError::Malformed)?
        .try_into()
        .map_err(|_| TokenError::Malformed)?;

    #[derive(Deserialize)]
    struct Kid {
        kid: String,
    }
    let Kid { kid } = serde_json::from_slice(&json).map_err(|_| TokenError::Malformed)?;
    let key = keys(&kid).ok_or(TokenError::UnknownKey)?;
    key.verify(
        format!("{PREFIX}.{payload}").as_bytes(),
        &Signature::from_bytes(&sig_bytes),
    )
    .map_err(|_| TokenError::BadSignature)?;
    serde_json::from_slice(&json).map_err(|_| TokenError::Malformed)
}

/// Verifica firma, `typ` y vigencia (`now` en segundos Unix).
///
/// El tipo se comprueba antes de deserializar los claims completos, así un
/// token válido de otro tipo da `WrongType` y no `Malformed`.
pub fn verify_typed<C: DeserializeOwned>(
    token: &str,
    typ: &str,
    keys: impl Fn(&str) -> Option<VerifyingKey>,
    now: i64,
) -> Result<C, TokenError> {
    #[derive(Deserialize)]
    struct Header {
        typ: String,
        exp: i64,
    }
    let value: serde_json::Value = verify_raw(token, keys)?;
    let h: Header = serde_json::from_value(value.clone()).map_err(|_| TokenError::Malformed)?;
    if h.typ != typ {
        return Err(TokenError::WrongType);
    }
    if now >= h.exp {
        return Err(TokenError::Expired);
    }
    serde_json::from_value(value).map_err(|_| TokenError::Malformed)
}

/// Verifica una licencia: firma, tipo y vigencia (`now` en segundos Unix).
pub fn verify_license(
    token: &str,
    keys: impl Fn(&str) -> Option<VerifyingKey>,
    now: i64,
) -> Result<LicenseClaims, TokenError> {
    verify_typed(token, TYP_LICENSE, keys, now)
}

/// Verifica un token de sesión de examen: firma, tipo y vigencia.
pub fn verify_exam_session(
    token: &str,
    keys: impl Fn(&str) -> Option<VerifyingKey>,
    now: i64,
) -> Result<ExamSessionClaims, TokenError> {
    verify_typed(token, TYP_EXAM_SESSION, keys, now)
}

/// Verifica un token de lanzamiento: firma, tipo y vigencia.
/// El consumo único (anti-replay por `jti`) lo hace quien lo canjea.
pub fn verify_launch(
    token: &str,
    keys: impl Fn(&str) -> Option<VerifyingKey>,
    now: i64,
) -> Result<LaunchClaims, TokenError> {
    verify_typed(token, TYP_LAUNCH, keys, now)
}

/// Verifica un token de entrada a Moodle: firma, tipo y vigencia.
/// La audiencia, el `launch_ref` y el `jti` los comprueba el plugin.
pub fn verify_entry(
    token: &str,
    keys: impl Fn(&str) -> Option<VerifyingKey>,
    now: i64,
) -> Result<EntryClaims, TokenError> {
    verify_typed(token, TYP_ENTRY, keys, now)
}

/// Identificador corto y estable de una clave pública (primeros 8 bytes, hex).
pub fn key_id(key: &VerifyingKey) -> String {
    key.as_bytes()[..8].iter().map(|b| format!("{b:02x}")).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn key() -> SigningKey {
        SigningKey::generate(&mut rand_core::OsRng)
    }

    fn license(kid: &str) -> LicenseClaims {
        LicenseClaims {
            typ: "license".into(),
            kid: kid.into(),
            institution_id: "inst_1".into(),
            site_id: "site_1".into(),
            site_url: "https://moodle.example.edu".into(),
            plan: "pro".into(),
            status: LicenseStatus::Active,
            seats: 500,
            features: vec!["kiosk".into(), "local_ai".into()],
            iat: 100,
            exp: 200,
        }
    }

    #[test]
    fn firma_y_verifica_licencia() {
        let k = key();
        let pk = k.verifying_key();
        let kid = key_id(&pk);
        let token = sign(&license(&kid), &k);
        let lookup = |id: &str| (id == kid).then_some(pk);
        assert_eq!(verify_license(&token, lookup, 150).unwrap(), license(&kid));
        assert_eq!(verify_license(&token, lookup, 200), Err(TokenError::Expired));
        assert_eq!(
            verify_exam_session(&token, lookup, 150),
            Err(TokenError::WrongType)
        );
    }

    #[test]
    fn rechaza_firma_de_otra_clave_y_payload_alterado() {
        let k = key();
        let otra = key().verifying_key();
        let kid = key_id(&k.verifying_key());
        let token = sign(&license(&kid), &k);
        assert_eq!(
            verify_license(&token, |_| Some(otra), 150),
            Err(TokenError::BadSignature)
        );

        let mut alterada = license(&kid);
        alterada.seats = 999_999;
        let falso_payload = B64.encode(serde_json::to_vec(&alterada).unwrap());
        let sig = token.rsplit('.').next().unwrap();
        let falso = format!("{PREFIX}.{falso_payload}.{sig}");
        assert_eq!(
            verify_license(&falso, |_| Some(k.verifying_key()), 150),
            Err(TokenError::BadSignature)
        );
    }

    #[test]
    fn kid_desconocido() {
        let k = key();
        let token = sign(&license("nope"), &k);
        assert_eq!(verify_license(&token, |_| None, 150), Err(TokenError::UnknownKey));
    }

    fn launch(kid: &str) -> LaunchClaims {
        LaunchClaims {
            typ: TYP_LAUNCH.into(),
            kid: kid.into(),
            jti: "lch_1".into(),
            site_id: "site_1".into(),
            institution_id: "inst_1".into(),
            session_id: "exs_1".into(),
            moodle_user_id: 42,
            quiz_id: 7,
            cmid: 31,
            iat: 100,
            exp: 400,
        }
    }

    #[test]
    fn lanzamiento_y_entrada_no_se_confunden() {
        let k = key();
        let pk = k.verifying_key();
        let kid = key_id(&pk);
        let lookup = |id: &str| (id == kid).then_some(pk);

        let l = sign(&launch(&kid), &k);
        assert_eq!(verify_launch(&l, lookup, 200).unwrap(), launch(&kid));
        assert_eq!(verify_launch(&l, lookup, 400), Err(TokenError::Expired));
        assert_eq!(verify_entry(&l, lookup, 200), Err(TokenError::WrongType));
        assert_eq!(verify_exam_session(&l, lookup, 200), Err(TokenError::WrongType));

        let e = EntryClaims {
            typ: TYP_ENTRY.into(),
            kid: kid.clone(),
            jti: "ent_1".into(),
            aud: "https://aula.demo.edu.pe".into(),
            site_id: "site_1".into(),
            session_id: "exs_1".into(),
            launch_ref: "ref".into(),
            moodle_user_id: 42,
            cmid: 31,
            quiz_id: 7,
            iat: 100,
            exp: 160,
        };
        let t = sign(&e, &k);
        assert_eq!(verify_entry(&t, lookup, 150).unwrap(), e);
        assert_eq!(verify_launch(&t, lookup, 150), Err(TokenError::WrongType));
    }
}

/// Token fijo compartido con los tests del plugin de Moodle
/// (`moodle-plugin/quizaccess_qawana/tests/local/token_test.php`): demuestra
/// que lo que firma Rust lo verifica PHP con sodium. Ed25519 es determinista,
/// así que el token no cambia mientras no cambie el formato.
#[cfg(test)]
mod fixture_php {
    use super::*;

    /// Semilla de prueba (32 bytes a 7). Nunca se usa fuera de los tests.
    const SEED: [u8; 32] = [7; 32];

    pub(crate) fn entry() -> EntryClaims {
        EntryClaims {
            typ: TYP_ENTRY.into(),
            kid: key_id(&SigningKey::from_bytes(&SEED).verifying_key()),
            jti: "ent_fixture".into(),
            aud: "https://www.example.com/moodle".into(),
            site_id: "site_fixture".into(),
            session_id: "exs_fixture".into(),
            launch_ref: "0123456789abcdef0123456789abcdef".into(),
            moodle_user_id: 42,
            cmid: 31,
            quiz_id: 7,
            iat: 1_764_590_000,
            exp: 4_102_444_800, // 2100-01-01
        }
    }

    /// Mismos valores que `token_test.php`.
    pub(crate) const PUBLIC_KEY: &str = "6kpsY-KcUgq-9VB7Ey7F-ZVHdq6-vnuSQh7qaRRG0iw";
    pub(crate) const TOKEN: &str = "qw1.eyJ0eXAiOiJtb29kbGVfZW50cnkiLCJraWQiOiJlYTRhNmM2M2UyOWM1MjBhIiwianRpIjoiZW50X2ZpeHR1cmUiLCJhdWQiOiJodHRwczovL3d3dy5leGFtcGxlLmNvbS9tb29kbGUiLCJzaXRlX2lkIjoic2l0ZV9maXh0dXJlIiwic2Vzc2lvbl9pZCI6ImV4c19maXh0dXJlIiwibGF1bmNoX3JlZiI6IjAxMjM0NTY3ODlhYmNkZWYwMTIzNDU2Nzg5YWJjZGVmIiwibW9vZGxlX3VzZXJfaWQiOjQyLCJjbWlkIjozMSwicXVpel9pZCI6NywiaWF0IjoxNzY0NTkwMDAwLCJleHAiOjQxMDI0NDQ4MDB9.N-gcSxvQE-AswTu8JuvZz9mVjC6oJ5h53glV1Gb6DGLT7TiIoXoOBQnkLKwKb5CEWgEZK623EUDcdbw8sVebCQ";

    #[test]
    fn el_token_fijo_no_cambia() {
        let k = SigningKey::from_bytes(&SEED);
        assert_eq!(B64.encode(k.verifying_key().as_bytes()), PUBLIC_KEY);
        assert_eq!(sign(&entry(), &k), TOKEN, "cambió el formato: actualiza también token_test.php");
        assert_eq!(verify_entry(TOKEN, |_| Some(k.verifying_key()), 0).unwrap(), entry());
    }
}
