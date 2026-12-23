//! API `/v1`: emparejamiento del teléfono, subida por partes y cierre.
//!
//! Todas las horas salen de PostgreSQL (`now()`) o del reloj del servidor;
//! nunca del teléfono ni de la app.

use axum::extract::{Path, State};
use axum::http::{HeaderMap, StatusCode};
use axum::Json;
use serde::Deserialize;
use serde_json::{json, Value};
use time::OffsetDateTime;
use uuid::Uuid;

use crate::acceso::{self, bearer};
use crate::error::{ApiError, ApiResult};
use crate::grabacion::{self, Grabacion, COLUMNAS};
use crate::secretos;
use crate::{unix_now, AppState};

#[derive(sqlx::FromRow)]
struct EstadoEmparejamiento {
    estado: String,
    grabacion_id: Uuid,
    vence_en: OffsetDateTime,
    canjeado_en: Option<OffsetDateTime>,
    confirmado_en: Option<OffsetDateTime>,
    session_id: String,
}

#[derive(sqlx::FromRow)]
struct PorConfirmar {
    grabacion_id: Uuid,
    estado: String,
    numero_confirmacion: Option<String>,
    token_hash: Option<String>,
    intentos_confirmar: i32,
    session_id: String,
}

#[derive(sqlx::FromRow)]
struct ParteGuardada {
    objeto: String,
    bytes_max: i64,
    subida_en: Option<OffsetDateTime>,
    sha256: Option<String>,
    bytes: Option<i64>,
}

fn ts(t: OffsetDateTime) -> i64 {
    t.unix_timestamp()
}

async fn grabacion_por_id(s: &AppState, id: Uuid) -> ApiResult<Grabacion> {
    sqlx::query_as::<_, Grabacion>(&format!("SELECT {COLUMNAS} FROM grabaciones WHERE id = $1"))
        .bind(id)
        .fetch_optional(&s.0.db)
        .await?
        .ok_or_else(|| ApiError::not_found("la grabación"))
}

/// Grabación de la sesión del token `exam_session` de la app.
async fn grabacion_de_sesion(s: &AppState, headers: &HeaderMap, id: Uuid) -> ApiResult<Grabacion> {
    let claims = acceso::sesion_examen(&s.0.cfg, bearer(headers)?, unix_now())?;
    let g = grabacion_por_id(s, id).await?;
    if g.session_id != claims.session_id {
        return Err(ApiError::forbidden("la grabación es de otra sesión"));
    }
    Ok(g)
}

/// Grabación del token de grabación del teléfono (ya confirmado y vigente).
async fn grabacion_de_telefono(s: &AppState, headers: &HeaderMap, id: Uuid) -> ApiResult<Grabacion> {
    let hash = secretos::sha256_hex(bearer(headers)?);
    let g = sqlx::query_as::<_, Grabacion>(&format!(
        "SELECT {COLUMNAS} FROM grabaciones WHERE token_grabacion_hash = $1 AND token_grabacion_exp > now()"
    ))
    .bind(&hash)
    .fetch_optional(&s.0.db)
    .await?;
    match g {
        Some(g) if g.id == id => Ok(g),
        Some(_) => Err(ApiError::forbidden("el token es de otra grabación")),
        None => {
            let pendiente: Option<(String,)> =
                sqlx::query_as("SELECT estado FROM emparejamientos WHERE token_hash = $1 AND estado = 'canjeado'")
                    .bind(&hash)
                    .fetch_optional(&s.0.db)
                    .await?;
            if pendiente.is_some() {
                Err(ApiError::conflict(
                    "pairing_unconfirmed",
                    "falta confirmar el número en la app de escritorio",
                ))
            } else {
                Err(ApiError::unauthorized())
            }
        }
    }
}

// ---------------------------------------------------------------------------
// Emparejamiento
// ---------------------------------------------------------------------------

#[derive(Deserialize)]
pub struct NuevoEmparejamiento {
    pub course_id: i64,
    /// Opcionales si el token de sesión ya los trae (ver `acceso::intento_de_sesion`).
    #[serde(default)]
    pub cmid: Option<i64>,
    #[serde(default)]
    pub attempt_id: Option<i64>,
}

/// `POST /v1/pairings` — la app de escritorio pide un QR para el teléfono.
pub async fn crear_emparejamiento(
    State(s): State<AppState>,
    headers: HeaderMap,
    Json(b): Json<NuevoEmparejamiento>,
) -> ApiResult<(StatusCode, Json<Value>)> {
    let c = acceso::sesion_examen(&s.0.cfg, bearer(&headers)?, unix_now())?;
    if b.course_id <= 0 {
        return Err(ApiError::bad_request("course_id debe ser positivo"));
    }
    if !grabacion::id_seguro(&c.site_id) {
        return Err(ApiError::bad_request("site_id no válido para una ruta"));
    }
    if !grabacion::id_seguro(&c.session_id) {
        return Err(ApiError::bad_request("session_id no válido para una ruta"));
    }
    let (cmid, attempt_id) = acceso::intento_de_sesion(&c, b.cmid, b.attempt_id)?;

    let mut tx = s.0.db.begin().await?;
    let g = sqlx::query_as::<_, Grabacion>(&format!(
        "INSERT INTO grabaciones (id, session_id, institution_id, site_id, moodle_user_id, course_id, quiz_id, cmid)
         VALUES ($1, $2, $3, $4, $5, $6, $7, $8)
         ON CONFLICT (session_id, fuente) DO UPDATE SET session_id = EXCLUDED.session_id
         RETURNING {COLUMNAS}"
    ))
    .bind(Uuid::new_v4())
    .bind(&c.session_id)
    .bind(&c.institution_id)
    .bind(&c.site_id)
    .bind(c.moodle_user_id)
    .bind(b.course_id)
    .bind(c.quiz_id)
    .bind(cmid)
    .fetch_one(&mut *tx)
    .await?;
    // El intento puede llegar después (`PUT …/attempt`); si ya está, no puede cambiar.
    let otro_intento = matches!((g.attempt_id, attempt_id), (Some(a), Some(b)) if a != b);
    if otro_intento || g.cmid != cmid || g.course_id != b.course_id {
        return Err(ApiError::conflict(
            "attempt_mismatch",
            "la sesión ya tiene una grabación de otro intento",
        ));
    }
    if g.reabrible() {
        reabrir(&mut tx, g.id).await?;
    } else if !matches!(g.estado.as_str(), "pendiente" | "grabando") {
        return Err(ApiError::conflict("recording_closed", "la grabación ya se cerró"));
    }
    if g.attempt_id.is_none() {
        if let Some(a) = attempt_id {
            fijar_intento(&mut tx, &g, a).await?;
        }
    }
    // Un emparejamiento nuevo anula los que no se completaron.
    sqlx::query("UPDATE emparejamientos SET estado = 'cancelado' WHERE grabacion_id = $1 AND estado IN ('pendiente', 'canjeado')")
        .bind(g.id)
        .execute(&mut *tx)
        .await?;

    let token = secretos::token();
    let codigo = secretos::codigo_corto();
    let id = Uuid::new_v4();
    let (vence,): (OffsetDateTime,) = sqlx::query_as(
        "INSERT INTO emparejamientos (id, grabacion_id, qr_hash, codigo_hash, vence_en)
         VALUES ($1, $2, $3, $4, now() + make_interval(secs => $5)) RETURNING vence_en",
    )
    .bind(id)
    .bind(g.id)
    .bind(secretos::sha256_hex(&token))
    .bind(secretos::sha256_hex(&codigo))
    .bind(s.0.cfg.pairing_ttl_secs as f64)
    .fetch_one(&mut *tx)
    .await?;
    tx.commit().await?;

    Ok((
        StatusCode::CREATED,
        Json(json!({
            "pairing_id": id,
            "recording_id": g.id,
            "qr_url": format!("{}#t={token}", s.0.cfg.mobile_url),
            "qr_token": token,
            "code": codigo,
            "expires_at": ts(vence),
            "server_time": unix_now(),
        })),
    ))
}

#[derive(Deserialize)]
pub struct NuevaGrabacionEscritorio {
    pub course_id: i64,
    #[serde(default)]
    pub cmid: Option<i64>,
    #[serde(default)]
    pub attempt_id: Option<i64>,
    /// La app graba con micrófono (por omisión, sí).
    #[serde(default = "si")]
    pub audio: bool,
}

fn si() -> bool {
    true
}

/// `POST /v1/recordings` — la app de escritorio graba todo el examen (perfil Laboratorio,
/// Casen 2026-12-18) y lo sube por partes igual que el teléfono. No hay emparejamiento: con el
/// token de sesión del SaaS recibe un token de grabación propio (más largo que el del
/// teléfono, para subir lo que quedó pendiente si se cortó internet). Si la sesión ya tiene
/// grabación del computador (la app se reinició), sigue la misma: `next_part` dice desde qué
/// número seguir y el token anterior deja de valer.
pub async fn crear_grabacion_escritorio(
    State(s): State<AppState>,
    headers: HeaderMap,
    Json(b): Json<NuevaGrabacionEscritorio>,
) -> ApiResult<(StatusCode, Json<Value>)> {
    let c = acceso::sesion_examen(&s.0.cfg, bearer(&headers)?, unix_now())?;
    if b.course_id <= 0 {
        return Err(ApiError::bad_request("course_id debe ser positivo"));
    }
    if !grabacion::id_seguro(&c.site_id) || !grabacion::id_seguro(&c.session_id) {
        return Err(ApiError::bad_request("site_id o session_id no válido para una ruta"));
    }
    let (cmid, attempt_id) = acceso::intento_de_sesion(&c, b.cmid, b.attempt_id)?;
    let cfg = &s.0.cfg;
    let token = secretos::token();

    let mut tx = s.0.db.begin().await?;
    let g = sqlx::query_as::<_, Grabacion>(&format!(
        "INSERT INTO grabaciones (id, session_id, institution_id, site_id, moodle_user_id, course_id, quiz_id, cmid,
                                  fuente, con_audio, retencion_dias)
         VALUES ($1, $2, $3, $4, $5, $6, $7, $8, '{esc}', $9, $10)
         ON CONFLICT (session_id, fuente) DO UPDATE SET session_id = EXCLUDED.session_id
         RETURNING {COLUMNAS}",
        esc = grabacion::FUENTE_ESCRITORIO
    ))
    .bind(Uuid::new_v4())
    .bind(&c.session_id)
    .bind(&c.institution_id)
    .bind(&c.site_id)
    .bind(c.moodle_user_id)
    .bind(b.course_id)
    .bind(c.quiz_id)
    .bind(cmid)
    .bind(b.audio)
    .bind(cfg.desktop_retention_days)
    .fetch_one(&mut *tx)
    .await?;
    let otro_intento = matches!((g.attempt_id, attempt_id), (Some(a), Some(b)) if a != b);
    if otro_intento || g.cmid != cmid || g.course_id != b.course_id {
        return Err(ApiError::conflict(
            "attempt_mismatch",
            "la sesión ya tiene una grabación de otro intento",
        ));
    }
    if g.reabrible() {
        reabrir(&mut tx, g.id).await?;
    } else if !matches!(g.estado.as_str(), "pendiente" | "grabando") {
        return Err(ApiError::conflict("recording_closed", "la grabación ya se cerró"));
    }
    if g.attempt_id.is_none() {
        if let Some(a) = attempt_id {
            fijar_intento(&mut tx, &g, a).await?;
        }
    }
    let (vence,): (OffsetDateTime,) = sqlx::query_as(
        "UPDATE grabaciones SET estado = 'grabando', token_grabacion_hash = $2,
                token_grabacion_exp = now() + make_interval(secs => $3), ultima_actividad = now()
         WHERE id = $1 RETURNING token_grabacion_exp",
    )
    .bind(g.id)
    .bind(secretos::sha256_hex(&token))
    .bind(cfg.desktop_token_ttl_secs as f64)
    .fetch_one(&mut *tx)
    .await?;
    let (ultima,): (Option<i32>,) = sqlx::query_as("SELECT max(numero) FROM partes WHERE grabacion_id = $1")
        .bind(g.id)
        .fetch_one(&mut *tx)
        .await?;
    tx.commit().await?;
    Ok((
        StatusCode::CREATED,
        Json(json!({
            "recording_id": g.id,
            "recording_token": token,
            "token_expires_at": ts(vence),
            "next_part": ultima.unwrap_or(0) + 1,
            "part_seconds": cfg.part_seconds,
            "max_part_bytes": cfg.part_max_bytes,
            "retention_days": cfg.desktop_retention_days,
            "server_time": unix_now(),
        })),
    ))
}

/// Vuelve a recibir video una grabación que había cerrado el servicio.
async fn reabrir(tx: &mut sqlx::PgConnection, id: Uuid) -> ApiResult<()> {
    sqlx::query(
        "UPDATE grabaciones SET estado = 'grabando', cierre_automatico = false, cierre_pedido_en = NULL,
                intentos_union = 0, vence_en = NULL, ultima_actividad = now()
         WHERE id = $1 AND cierre_automatico AND estado IN ('cerrando', 'procesando', 'lista', 'sin_grabacion')",
    )
    .bind(id)
    .execute(tx)
    .await?;
    tracing::info!(grabacion = %id, "reabierta: llegó más video");
    Ok(())
}

fn intento_ocupado() -> ApiError {
    ApiError::conflict("attempt_taken", "ese intento ya tiene una grabación de otra sesión")
}

/// Fija el intento de una grabación que aún no lo tiene. Si el estudiante cerró la app y volvió a
/// abrir el examen, Moodle retoma el mismo intento con una sesión nueva: la grabación de la sesión
/// anterior pasa a ser la primera parte de esta y se unen en un solo video. Una que ya cerró la
/// app (examen terminado) o de otro estudiante no se toca.
async fn fijar_intento(tx: &mut sqlx::PgConnection, g: &Grabacion, attempt_id: i64) -> ApiResult<()> {
    let anterior: Option<Grabacion> = sqlx::query_as(&format!(
        "SELECT {COLUMNAS} FROM grabaciones WHERE site_id = $1 AND attempt_id = $2 AND fuente = $3 AND id <> $4 FOR UPDATE"
    ))
    .bind(&g.site_id)
    .bind(attempt_id)
    .bind(&g.fuente)
    .bind(g.id)
    .fetch_optional(&mut *tx)
    .await?;
    if let Some(a) = anterior {
        let mismo = a.institution_id == g.institution_id
            && a.moodle_user_id == g.moodle_user_id
            && a.quiz_id == g.quiz_id
            && a.cmid == g.cmid;
        let abierta = matches!(a.estado.as_str(), "pendiente" | "grabando") || a.reabrible();
        if !mismo || !abierta {
            return Err(intento_ocupado());
        }
        sqlx::query("UPDATE grabaciones SET continua_en = $2 WHERE continua_en = $1")
            .bind(a.id)
            .bind(g.id)
            .execute(&mut *tx)
            .await?;
        sqlx::query(
            "UPDATE grabaciones SET attempt_id = NULL, estado = 'continuada', continua_en = $2, vence_en = NULL WHERE id = $1",
        )
        .bind(a.id)
        .bind(g.id)
        .execute(&mut *tx)
        .await?;
        tracing::info!(anterior = %a.id, grabacion = %g.id, attempt_id, "el intento sigue en otra sesión");
    }
    sqlx::query("UPDATE grabaciones SET attempt_id = $2 WHERE id = $1 AND attempt_id IS NULL")
        .bind(g.id)
        .bind(attempt_id)
        .execute(tx)
        .await
        .map_err(|e| match &e {
            sqlx::Error::Database(d) if d.constraint() == Some("grabaciones_intento") => intento_ocupado(),
            _ => e.into(),
        })?;
    Ok(())
}

#[derive(Deserialize)]
pub struct IntentoGrabacion {
    pub attempt_id: i64,
}

/// `PUT /v1/recordings/{id}/attempt` — la app avisa el intento de Moodle cuando lo crea
/// (al empezar el examen, después de emparejar el teléfono). Se fija una sola vez.
pub async fn fijar_intento_grabacion(
    State(s): State<AppState>,
    headers: HeaderMap,
    Path(id): Path<Uuid>,
    Json(b): Json<IntentoGrabacion>,
) -> ApiResult<Json<Value>> {
    let c = acceso::sesion_examen(&s.0.cfg, bearer(&headers)?, unix_now())?;
    if b.attempt_id <= 0 {
        return Err(ApiError::bad_request("attempt_id debe ser positivo"));
    }
    let firmado = c.attempt_id.or(acceso::ids_de_attempt_url(&c.attempt_url).0);
    if firmado.is_some_and(|f| f != b.attempt_id) {
        return Err(ApiError::forbidden("el intento no coincide con la sesión de examen"));
    }
    let attempt_id = b.attempt_id;
    let g = grabacion_por_id(&s, id).await?;
    if g.session_id != c.session_id {
        return Err(ApiError::forbidden("la grabación es de otra sesión"));
    }
    match g.attempt_id {
        Some(a) if a == attempt_id => {}
        Some(_) => {
            return Err(ApiError::conflict(
                "attempt_mismatch",
                "la grabación ya tiene otro intento",
            ))
        }
        None => {
            let mut tx = s.0.db.begin().await?;
            fijar_intento(&mut tx, &g, attempt_id).await?;
            tx.commit().await?;
        }
    }
    Ok(Json(json!({ "recording_id": g.id, "attempt_id": attempt_id })))
}

/// Tamaño máximo de la foto del encuadre (nginx deja pasar 64 KiB).
pub const ENCUADRE_MAX_BYTES: usize = 60_000;

/// `PUT /v1/recordings/{id}/frame` — el teléfono (ya confirmado) manda la foto del encuadre.
pub async fn guardar_encuadre(
    State(s): State<AppState>,
    headers: HeaderMap,
    Path(id): Path<Uuid>,
    cuerpo: axum::body::Bytes,
) -> ApiResult<StatusCode> {
    let g = grabacion_de_telefono(&s, &headers, id).await?;
    if cuerpo.len() > ENCUADRE_MAX_BYTES {
        return Err(ApiError::new(
            StatusCode::PAYLOAD_TOO_LARGE,
            "frame_too_large",
            format!("máximo {ENCUADRE_MAX_BYTES} bytes"),
        ));
    }
    if !cuerpo.starts_with(&[0xFF, 0xD8, 0xFF]) {
        return Err(ApiError::new(
            StatusCode::UNSUPPORTED_MEDIA_TYPE,
            "unsupported_type",
            "sólo image/jpeg",
        ));
    }
    sqlx::query("UPDATE grabaciones SET encuadre = $2, encuadre_en = now(), ultima_actividad = now() WHERE id = $1")
        .bind(g.id)
        .bind(cuerpo.as_ref())
        .execute(&s.0.db)
        .await?;
    Ok(StatusCode::NO_CONTENT)
}

/// `GET /v1/recordings/{id}/frame` — la app muestra la foto del encuadre al estudiante.
pub async fn ver_encuadre(
    State(s): State<AppState>,
    headers: HeaderMap,
    Path(id): Path<Uuid>,
) -> ApiResult<axum::response::Response> {
    use axum::response::IntoResponse;
    let g = grabacion_de_sesion(&s, &headers, id).await?;
    let fila: Option<(Option<Vec<u8>>, Option<OffsetDateTime>)> =
        sqlx::query_as("SELECT encuadre, encuadre_en FROM grabaciones WHERE id = $1")
            .bind(g.id)
            .fetch_optional(&s.0.db)
            .await?;
    let Some((Some(jpeg), Some(cuando))) = fila else {
        return Err(ApiError::not_found("la foto del encuadre"));
    };
    Ok((
        [
            (axum::http::header::CONTENT_TYPE, "image/jpeg".to_string()),
            (axum::http::header::CACHE_CONTROL, "no-store".to_string()),
            (
                axum::http::HeaderName::from_static("x-frame-time"),
                cuando.unix_timestamp().to_string(),
            ),
        ],
        jpeg,
    )
        .into_response())
}

/// `GET /v1/pairings/{id}` — la app consulta si el teléfono ya canjeó.
pub async fn estado_emparejamiento(
    State(s): State<AppState>,
    headers: HeaderMap,
    Path(id): Path<Uuid>,
) -> ApiResult<Json<Value>> {
    let c = acceso::sesion_examen(&s.0.cfg, bearer(&headers)?, unix_now())?;
    let row: Option<EstadoEmparejamiento> = sqlx::query_as(
        "SELECT e.estado, e.grabacion_id, e.vence_en, e.canjeado_en, e.confirmado_en, g.session_id
             FROM emparejamientos e JOIN grabaciones g ON g.id = e.grabacion_id WHERE e.id = $1",
    )
    .bind(id)
    .fetch_optional(&s.0.db)
    .await?;
    let EstadoEmparejamiento {
        estado,
        grabacion_id,
        vence_en: vence,
        canjeado_en: canjeado,
        confirmado_en: confirmado,
        session_id: sesion,
    } = row.ok_or_else(|| ApiError::not_found("el emparejamiento"))?;
    if sesion != c.session_id {
        return Err(ApiError::forbidden("el emparejamiento es de otra sesión"));
    }
    let estado = if estado == "pendiente" && vence.unix_timestamp() <= unix_now() {
        "vencido".into()
    } else {
        estado
    };
    Ok(Json(json!({
        "pairing_id": id,
        "recording_id": grabacion_id,
        "status": estado,
        "expires_at": ts(vence),
        "claimed_at": canjeado.map(ts),
        "confirmed_at": confirmado.map(ts),
    })))
}

#[derive(Deserialize)]
pub struct Canje {
    pub token: Option<String>,
    pub code: Option<String>,
}

/// `POST /v1/pairings/claim` — el teléfono canjea el QR (o el código corto).
pub async fn canjear(State(s): State<AppState>, headers: HeaderMap, Json(b): Json<Canje>) -> ApiResult<Json<Value>> {
    let now = unix_now();
    let ip = crate::ip_cliente(&headers).unwrap_or_else(|| "desconocida".into());
    if s.0.bloqueada(&ip, now) {
        return Err(ApiError::new(
            StatusCode::TOO_MANY_REQUESTS,
            "too_many_attempts",
            "demasiados intentos; espera unos minutos",
        ));
    }
    let (columna, hash) = match (b.token.as_deref(), b.code.as_deref()) {
        (Some(t), None) if !t.is_empty() => ("qr_hash", secretos::sha256_hex(t.trim())),
        (None, Some(c)) if !c.is_empty() => ("codigo_hash", secretos::sha256_hex(&secretos::normalizar_codigo(c))),
        _ => return Err(ApiError::bad_request("envía token o code")),
    };
    let token = secretos::token();
    let numero = secretos::numero_confirmacion();
    let row: Option<(Uuid, Uuid)> = sqlx::query_as(&format!(
        "UPDATE emparejamientos SET estado = 'canjeado', canjeado_en = now(), numero_confirmacion = $2, token_hash = $3
         WHERE {columna} = $1 AND estado = 'pendiente' AND vence_en > now()
         RETURNING id, grabacion_id"
    ))
    .bind(&hash)
    .bind(&numero)
    .bind(secretos::sha256_hex(&token))
    .fetch_optional(&s.0.db)
    .await?;
    let Some((pairing_id, grabacion_id)) = row else {
        s.0.anotar_fallo(&ip, now);
        return Err(ApiError::new(
            StatusCode::GONE,
            "pairing_invalid",
            "el código no existe, venció o ya se usó",
        ));
    };
    let cfg = &s.0.cfg;
    Ok(Json(json!({
        "pairing_id": pairing_id,
        "recording_id": grabacion_id,
        "recording_token": token,
        "confirmation_number": numero,
        "part_seconds": cfg.part_seconds,
        "max_part_bytes": cfg.part_max_bytes,
        "server_time": now,
    })))
}

#[derive(Deserialize)]
pub struct Confirmacion {
    pub number: String,
}

/// `POST /v1/pairings/{id}/confirm` — la app confirma el número que muestra el teléfono.
pub async fn confirmar(
    State(s): State<AppState>,
    headers: HeaderMap,
    Path(id): Path<Uuid>,
    Json(b): Json<Confirmacion>,
) -> ApiResult<Json<Value>> {
    let c = acceso::sesion_examen(&s.0.cfg, bearer(&headers)?, unix_now())?;
    let mut tx = s.0.db.begin().await?;
    let row: Option<PorConfirmar> = sqlx::query_as(
        "SELECT e.grabacion_id, e.estado, e.numero_confirmacion, e.token_hash, e.intentos_confirmar, g.session_id
         FROM emparejamientos e JOIN grabaciones g ON g.id = e.grabacion_id WHERE e.id = $1 FOR UPDATE OF e",
    )
    .bind(id)
    .fetch_optional(&mut *tx)
    .await?;
    let PorConfirmar {
        grabacion_id,
        estado,
        numero_confirmacion: numero,
        token_hash,
        intentos_confirmar: intentos,
        session_id: sesion,
    } = row.ok_or_else(|| ApiError::not_found("el emparejamiento"))?;
    if sesion != c.session_id {
        return Err(ApiError::forbidden("el emparejamiento es de otra sesión"));
    }
    if estado == "confirmado" {
        return Ok(Json(json!({ "status": "confirmed", "recording_id": grabacion_id })));
    }
    if estado != "canjeado" {
        return Err(ApiError::conflict(
            "pairing_not_claimed",
            "el teléfono todavía no canjeó el código",
        ));
    }
    let ok = numero.as_deref().is_some_and(|n| secretos::iguales(n, b.number.trim()));
    if !ok {
        let intentos = intentos + 1;
        let cancelar = intentos >= s.0.cfg.max_confirm_attempts;
        sqlx::query(
            "UPDATE emparejamientos SET intentos_confirmar = $2,
                    estado = CASE WHEN $3 THEN 'cancelado' ELSE estado END WHERE id = $1",
        )
        .bind(id)
        .bind(intentos)
        .bind(cancelar)
        .execute(&mut *tx)
        .await?;
        tx.commit().await?;
        return Err(if cancelar {
            ApiError::conflict("pairing_cancelled", "demasiados intentos; empareja de nuevo")
        } else {
            ApiError::new(
                StatusCode::UNPROCESSABLE_ENTITY,
                "wrong_number",
                "el número no coincide",
            )
        });
    }
    sqlx::query("UPDATE emparejamientos SET estado = 'confirmado', confirmado_en = now() WHERE id = $1")
        .bind(id)
        .execute(&mut *tx)
        .await?;
    // El token del teléfono se activa ahora; reemplaza al de un teléfono anterior.
    sqlx::query(
        "UPDATE grabaciones SET token_grabacion_hash = $2, token_grabacion_exp = now() + make_interval(secs => $3), ultima_actividad = now(),
                estado = CASE WHEN estado = 'pendiente' THEN 'grabando' ELSE estado END
         WHERE id = $1",
    )
    .bind(grabacion_id)
    .bind(token_hash)
    .bind(s.0.cfg.recording_token_ttl_secs as f64)
    .execute(&mut *tx)
    .await?;
    tx.commit().await?;
    Ok(Json(json!({ "status": "confirmed", "recording_id": grabacion_id })))
}

// ---------------------------------------------------------------------------
// Partes
// ---------------------------------------------------------------------------

#[derive(Deserialize)]
pub struct PedidoParte {
    pub n: i32,
    pub content_type: String,
    pub bytes: i64,
}

/// `POST /v1/recordings/{id}/parts` — URL firmada V4 para subir una parte.
pub async fn pedir_parte(
    State(s): State<AppState>,
    headers: HeaderMap,
    Path(id): Path<Uuid>,
    Json(b): Json<PedidoParte>,
) -> ApiResult<Json<Value>> {
    let g = grabacion_de_telefono(&s, &headers, id).await?;
    // Una que siguió en otra sesión recibe lo que le quedó pendiente mientras el video no se una.
    let sucesora = match g.continua_en {
        Some(id) => Some(grabacion_por_id(&s, id).await?.estado),
        None => None,
    };
    if g.reabrible() {
        let mut conn = s.0.db.acquire().await?;
        reabrir(&mut conn, g.id).await?;
    } else if !matches!(
        sucesora.as_deref().unwrap_or(&g.estado),
        "pendiente" | "grabando" | "cerrando"
    ) {
        return Err(ApiError::conflict(
            "recording_closed",
            "la grabación ya no recibe partes",
        ));
    }
    let cfg = &s.0.cfg;
    if !(1..=999_999).contains(&b.n) {
        return Err(ApiError::bad_request("n debe estar entre 1 y 999999"));
    }
    if b.bytes <= 0 || b.bytes > cfg.part_max_bytes {
        return Err(ApiError::new(
            StatusCode::PAYLOAD_TOO_LARGE,
            "part_too_large",
            format!("máximo {} bytes", cfg.part_max_bytes),
        ));
    }
    let (tipo, ext) = grabacion::tipo_video(&b.content_type).ok_or_else(|| {
        ApiError::new(
            StatusCode::UNSUPPORTED_MEDIA_TYPE,
            "unsupported_type",
            "sólo video/mp4 o video/webm",
        )
    })?;
    let objeto = g.objeto_parte(b.n, ext);

    // La primera vez fija la hora de la parte; si se pide de nuevo (reintento), se conserva.
    let row: Option<(Option<OffsetDateTime>, OffsetDateTime)> = sqlx::query_as(
        "INSERT INTO partes (grabacion_id, numero, objeto, tipo, bytes_max) VALUES ($1, $2, $3, $4, $5)
         ON CONFLICT (grabacion_id, numero) DO UPDATE
            SET objeto = EXCLUDED.objeto, tipo = EXCLUDED.tipo, bytes_max = EXCLUDED.bytes_max
            WHERE partes.subida_en IS NULL
         RETURNING subida_en, pedida_en",
    )
    .bind(g.id)
    .bind(b.n)
    .bind(&objeto)
    .bind(tipo)
    .bind(b.bytes)
    .fetch_optional(&s.0.db)
    .await?;
    let Some((_, pedida)) = row else {
        return Err(ApiError::conflict("part_already_uploaded", "esa parte ya se subió"));
    };
    sqlx::query("UPDATE grabaciones SET ultima_actividad = now() WHERE id = $1")
        .bind(g.id)
        .execute(&s.0.db)
        .await?;
    let now = unix_now();
    let url =
        s.0.almacen
            .firmar_put(&objeto, tipo, b.bytes, cfg.upload_url_ttl_secs, now)
            .await
            .map_err(ApiError::internal)?;
    Ok(Json(json!({
        "n": b.n,
        "object": objeto,
        "url": url.url,
        "method": url.method,
        "headers": url.headers,
        "expires_at": url.expires_at,
        "part_time": ts(pedida),
        // El teléfono deja de grabar cuando ve `cerrando`: la app terminó el examen, o el examen
        // siguió en otra sesión con su propia grabación.
        "recording_status": match (g.estado.as_str(), g.reabrible()) {
            ("continuada", _) => "cerrando",
            (_, true) => "grabando",
            (e, _) => e,
        },
        "server_time": now,
    })))
}

#[derive(Deserialize)]
pub struct ParteLista {
    pub sha256: String,
}

/// `POST /v1/recordings/{id}/parts/{n}/done` — el teléfono avisa que subió la parte.
pub async fn parte_subida(
    State(s): State<AppState>,
    headers: HeaderMap,
    Path((id, n)): Path<(Uuid, i32)>,
    Json(b): Json<ParteLista>,
) -> ApiResult<Json<Value>> {
    let g = grabacion_de_telefono(&s, &headers, id).await?;
    let sha = b.sha256.trim().to_ascii_lowercase();
    if sha.len() != 64 || !sha.bytes().all(|c| c.is_ascii_hexdigit()) {
        return Err(ApiError::bad_request("sha256 debe ser hex de 64 caracteres"));
    }
    let parte: Option<ParteGuardada> = sqlx::query_as(
        "SELECT objeto, bytes_max, subida_en, sha256, bytes FROM partes WHERE grabacion_id = $1 AND numero = $2",
    )
    .bind(g.id)
    .bind(n)
    .fetch_optional(&s.0.db)
    .await?;
    let ParteGuardada {
        objeto,
        bytes_max: max,
        subida_en: subida,
        sha256: sha_previo,
        bytes: bytes_previos,
    } = parte.ok_or_else(|| ApiError::not_found("la parte"))?;
    if let Some(t) = subida {
        if sha_previo.as_deref() == Some(sha.as_str()) {
            return Ok(Json(json!({ "n": n, "received_at": ts(t), "bytes": bytes_previos })));
        }
        return Err(ApiError::conflict(
            "part_already_uploaded",
            "esa parte ya se registró con otro hash",
        ));
    }
    let tamano = s.0.almacen.tamano(&objeto).await.map_err(ApiError::internal)?;
    let Some(tamano) = tamano else {
        return Err(ApiError::conflict("part_missing", "la parte no está en el bucket"));
    };
    if tamano > max {
        return Err(ApiError::new(
            StatusCode::PAYLOAD_TOO_LARGE,
            "part_too_large",
            "la parte supera el tamaño pedido",
        ));
    }
    sqlx::query("UPDATE grabaciones SET ultima_actividad = now() WHERE id = $1")
        .bind(g.id)
        .execute(&s.0.db)
        .await?;
    let (t,): (OffsetDateTime,) = sqlx::query_as(
        "UPDATE partes SET subida_en = now(), sha256 = $3, bytes = $4 WHERE grabacion_id = $1 AND numero = $2 RETURNING subida_en",
    )
    .bind(g.id)
    .bind(n)
    .bind(&sha)
    .bind(tamano)
    .fetch_one(&s.0.db)
    .await?;
    Ok(Json(json!({ "n": n, "received_at": ts(t), "bytes": tamano })))
}

/// `POST /v1/recordings/{id}/finish` — fin del examen. Lo llama la app (con su
/// token de sesión) o el teléfono (con su token de grabación).
pub async fn cerrar(State(s): State<AppState>, headers: HeaderMap, Path(id): Path<Uuid>) -> ApiResult<Json<Value>> {
    let token = bearer(&headers)?;
    let g = if token.starts_with("qw1.") {
        grabacion_de_sesion(&s, &headers, id).await?
    } else {
        grabacion_de_telefono(&s, &headers, id).await?
    };
    let (estado, cierre): (String, Option<OffsetDateTime>) = sqlx::query_as(
        // Si ya la había cerrado el servicio, se une otra vez con lo que haya llegado después.
        "UPDATE grabaciones SET
                estado = CASE WHEN estado IN ('pendiente', 'grabando') OR (cierre_automatico
                    AND estado IN ('procesando', 'lista', 'sin_grabacion')) THEN 'cerrando' ELSE estado END,
                cierre_pedido_en = CASE WHEN cierre_automatico THEN now() ELSE COALESCE(cierre_pedido_en, now()) END,
                intentos_union = CASE WHEN cierre_automatico THEN 0 ELSE intentos_union END,
                cierre_automatico = false
         WHERE id = $1 RETURNING estado, cierre_pedido_en",
    )
    .bind(g.id)
    .fetch_one(&s.0.db)
    .await?;
    Ok(Json(json!({
        "recording_id": g.id,
        "status": estado,
        "merge_after": cierre.map(|c| ts(c) + s.0.cfg.finish_grace_secs),
    })))
}

/// `GET /v1/recordings/{id}` — estado para la app de escritorio.
pub async fn estado_grabacion(
    State(s): State<AppState>,
    headers: HeaderMap,
    Path(id): Path<Uuid>,
) -> ApiResult<Json<Value>> {
    let g = grabacion_de_sesion(&s, &headers, id).await?;
    let (pedidas, subidas, ultima): (i64, i64, Option<OffsetDateTime>) =
        sqlx::query_as("SELECT count(*), count(subida_en), max(subida_en) FROM partes WHERE grabacion_id = $1")
            .bind(g.id)
            .fetch_one(&s.0.db)
            .await?;
    Ok(Json(json!({
        "recording_id": g.id,
        "status": g.estado,
        "parts_requested": pedidas,
        "parts_uploaded": subidas,
        "last_part_at": ultima.map(ts),
        "gaps": g.huecos.0,
        "source": g.fuente,
        "expires_at": g.vence_en.map(ts),
        "final_sha256": g.final_sha256,
        "duration_seconds": g.duracion_seg,
        "server_time": unix_now(),
    })))
}
