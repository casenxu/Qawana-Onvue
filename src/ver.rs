//! `/ver` y `/descargar`: entrada desde Moodle (o el panel) con un token `qw1`
//! `recording_access` de un solo uso. Cada uso queda en la auditoría.

use axum::extract::{Query, State};
use axum::http::{header, HeaderMap, HeaderValue, StatusCode};
use axum::response::{Html, IntoResponse, Response};
use serde::Deserialize;

use crate::acceso::{self, Accion, Fuente, RecordingAccessClaims};
use crate::error::{ApiError, ApiResult};
use crate::grabacion::{Grabacion, COLUMNAS};
use crate::{cdn, unix_now, AppState};

#[derive(Deserialize)]
pub struct ConToken {
    pub t: String,
    /// Segundo del video donde empezar (incidencia del Laboratorio, Casen 2026-12-21).
    #[serde(default)]
    pub at: Option<u32>,
}

/// Verifica el token, consume su `jti`, busca la grabación y deja la auditoría.
async fn entrar(
    s: &AppState,
    headers: &HeaderMap,
    token: &str,
    accion: Accion,
) -> ApiResult<(RecordingAccessClaims, Grabacion)> {
    let now = unix_now();
    let c = acceso::token_acceso(&s.0.cfg, token, accion, now)?;
    let mut tx = s.0.db.begin().await?;
    let nuevo = sqlx::query(
        "INSERT INTO jti_usados (jti, vence_en) VALUES ($1, to_timestamp($2)) ON CONFLICT (jti) DO NOTHING",
    )
    .bind(&c.jti)
    .bind(c.exp as f64)
    .execute(&mut *tx)
    .await?
    .rows_affected();
    if nuevo == 0 {
        return Err(ApiError::new(
            StatusCode::UNAUTHORIZED,
            "token_used",
            "el enlace ya se usó; vuelve a abrirlo desde Moodle",
        ));
    }
    let g = sqlx::query_as::<_, Grabacion>(&format!(
        "SELECT {COLUMNAS} FROM grabaciones WHERE site_id = $1 AND attempt_id = $2 AND institution_id = $3 AND fuente = $4"
    ))
    .bind(&c.site_id)
    .bind(c.attempt_id)
    .bind(&c.institution_id)
    .bind(c.source.columna())
    .fetch_optional(&mut *tx)
    .await?
    .ok_or_else(|| ApiError::not_found("la grabación de ese intento"))?;
    let agente = headers
        .get(header::USER_AGENT)
        .and_then(|v| v.to_str().ok())
        .map(|v| v.chars().take(300).collect::<String>());
    sqlx::query(
        "INSERT INTO auditoria (grabacion_id, accion, site_id, moodle_user_id, jti, ip, agente) VALUES ($1, $2, $3, $4, $5, $6, $7)",
    )
    .bind(g.id)
    .bind(accion.as_str())
    .bind(&c.site_id)
    .bind(c.moodle_user_id)
    .bind(&c.jti)
    .bind(crate::ip_cliente(headers))
    .bind(agente)
    .execute(&mut *tx)
    .await?;
    tx.commit().await?;
    Ok((c, g))
}

fn firma_de(s: &AppState, g: &Grabacion) -> String {
    let cfg = &s.0.cfg;
    let prefijo = format!("{}/{}/", cfg.cdn_url, g.carpeta());
    cdn::firma_prefijo(
        &prefijo,
        &cfg.cdn_key_name,
        &cfg.cdn_key,
        unix_now() + cfg.cdn_url_ttl_secs,
    )
}

fn esc(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
        .replace('\'', "&#39;")
}

fn hora(t: i64) -> String {
    time::OffsetDateTime::from_unix_timestamp(t)
        .ok()
        .and_then(|t| {
            t.format(time::macros::format_description!("[hour]:[minute]:[second]"))
                .ok()
        })
        .unwrap_or_default()
}

fn estado_legible(estado: &str) -> &'static str {
    match estado {
        "pendiente" => "El teléfono todavía no se emparejó.",
        "grabando" => {
            "La grabación está en curso. Si el examen ya terminó, se cierra sola unos 5 minutos después \
             del último video recibido; vuelve a intentarlo en unos minutos."
        }
        "cerrando" | "procesando" => "La grabación se está procesando. Vuelve a intentarlo en unos minutos.",
        "sin_grabacion" => "No hay video para este intento.",
        "fallida" => "No se pudo procesar la grabación. Avisa a soporte de Qawana.",
        "vencida" => "La grabación venció y se borró: se guarda 30 días después del examen.",
        _ => "La grabación no está disponible.",
    }
}

/// Título de la página según la grabación: la del teléfono es lateral; la del computador, del examen.
fn titulo(f: Fuente) -> &'static str {
    match f {
        Fuente::Phone => "Grabación lateral",
        Fuente::Desktop => "Grabación del examen",
    }
}

fn pagina(cuerpo: String, cdn: &str) -> Response {
    // El título de la pestaña es el mismo <h1> de la página (lateral o del examen).
    let titulo_pestana = cuerpo
        .split("<h1>")
        .nth(1)
        .and_then(|x| x.split("</h1>").next())
        .unwrap_or("Grabación")
        .to_string();
    let mut r = Html(format!(
        "<!DOCTYPE html><html lang=\"es\"><head><meta charset=\"utf-8\">\
         <meta name=\"viewport\" content=\"width=device-width, initial-scale=1\">\
         <title>{titulo_pestana} · Qawana</title><style>\
         body{{font-family:system-ui,sans-serif;margin:0;padding:24px;background:#f6f7f9;color:#1d2330}}\
         main{{max-width:960px;margin:auto}}video{{width:100%;background:#000;border-radius:8px}}\
         dl{{display:grid;grid-template-columns:max-content 1fr;gap:4px 16px}}dt{{color:#5b6475}}\
         code{{word-break:break-all}}ul{{padding-left:20px}}</style></head><body><main>{cuerpo}</main></body></html>"
    ))
    .into_response();
    let h = r.headers_mut();
    h.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    h.insert(header::REFERRER_POLICY, HeaderValue::from_static("no-referrer"));
    h.insert(header::X_FRAME_OPTIONS, HeaderValue::from_static("DENY"));
    h.insert(header::X_CONTENT_TYPE_OPTIONS, HeaderValue::from_static("nosniff"));
    if let Ok(v) = HeaderValue::from_str(&format!(
        "default-src 'none'; media-src {cdn}; img-src {cdn}; style-src 'unsafe-inline'; base-uri 'none'; form-action 'none'"
    )) {
        h.insert(header::CONTENT_SECURITY_POLICY, v);
    }
    r
}

/// `GET /ver?t=<token>` — reproductor con URL del CDN firmada por 5 minutos.
pub async fn ver(State(s): State<AppState>, headers: HeaderMap, Query(q): Query<ConToken>) -> ApiResult<Response> {
    let cdn_url = &s.0.cfg.cdn_url;
    let (c, g) = match entrar(&s, &headers, &q.t, Accion::View).await {
        Ok(v) => v,
        // El docente llega desde «Ver» del reporte de Moodle: una página, no un JSON.
        Err(e) if e.status == StatusCode::NOT_FOUND => {
            let fuente = acceso::token_acceso(&s.0.cfg, &q.t, Accion::View, unix_now())
                .map(|c| c.source)
                .unwrap_or_default();
            let texto = match fuente {
                Fuente::Phone => {
                    "No hay grabación lateral para este intento: el estudiante no conectó la segunda cámara."
                }
                Fuente::Desktop => "No hay grabación del examen para este intento.",
            };
            let mut r = pagina(format!("<h1>{}</h1><p>{texto}</p>", titulo(fuente)), cdn_url);
            *r.status_mut() = StatusCode::NOT_FOUND;
            return Ok(r);
        }
        Err(e) => return Err(e),
    };
    let titulo = titulo(c.source);
    let estado = if g.vencida(unix_now()) {
        "vencida"
    } else if g.inactiva(s.0.cfg.idle_secs, unix_now()) {
        // Ya no llega video: está en la cola para cerrarse y unirse, no «en curso».
        "procesando"
    } else {
        g.estado.as_str()
    };
    if estado != "lista" {
        return Ok(pagina(
            format!("<h1>{titulo}</h1><p>{}</p>", estado_legible(estado)),
            cdn_url,
        ));
    }
    let firma = firma_de(&s, &g);
    let base = format!("{}/", g.carpeta());
    let mut video = cdn::url(cdn_url, &format!("{base}final.mp4"), &firma, None);
    // Desde la incidencia: el reproductor empieza en ese segundo (fragmento de medios #t=).
    let desde =
        q.at.filter(|&a| a > 0 && g.duracion_seg.is_none_or(|d| f64::from(a) < d));
    if let Some(a) = desde {
        video.push_str(&format!("#t={a}"));
    }
    let aviso_desde = desde
        .map(|a| {
            format!(
                "<p>Empieza en el minuto {}:{:02}, donde se registró la incidencia.</p>",
                a / 60,
                a % 60
            )
        })
        .unwrap_or_default();
    let poster = if g.miniaturas.unwrap_or(0) > 0 {
        format!(
            " poster=\"{}\"",
            esc(&cdn::url(cdn_url, &g.objeto_miniatura(1), &firma, None))
        )
    } else {
        String::new()
    };
    let huecos = if g.huecos.0.is_empty() {
        "<p>Sin huecos: el video cubre todo el examen.</p>".to_string()
    } else {
        let items: String = g
            .huecos
            .0
            .iter()
            .map(|h| {
                let que = if h.tipo == "sin_video" {
                    "Sin video"
                } else {
                    "Hora incierta"
                };
                format!("<li>{que} de {} a {} (UTC)</li>", hora(h.desde), hora(h.hasta))
            })
            .collect();
        format!("<ul>{items}</ul>")
    };
    let vence = g
        .vence_en
        .and_then(|v| v.format(time::macros::format_description!("[day]/[month]/[year]")).ok())
        .map(|v| format!("<dt>Se borra el</dt><dd>{v}</dd>"))
        .unwrap_or_default();
    let cuerpo = format!(
        "<h1>{titulo}</h1>\
         {aviso_desde}<video controls preload=\"metadata\" src=\"{video}\"{poster}></video>\
         <h2>Huecos</h2>{huecos}\
         <h2>Integridad</h2><dl>\
         <dt>Intento</dt><dd>{intento}</dd><dt>Duración</dt><dd>{dur} s</dd>\
         <dt>SHA-256 del MP4</dt><dd><code>{sha}</code></dd>{vence}</dl>\
         <p>Este enlace vence en 5 minutos. Cada vista queda registrada.</p>",
        video = esc(&video),
        intento = g.attempt_id.map_or_else(|| "—".into(), |a| a.to_string()),
        dur = g.duracion_seg.map(|d| format!("{d:.0}")).unwrap_or_else(|| "—".into()),
        sha = esc(g.final_sha256.as_deref().unwrap_or("—")),
    );
    Ok(pagina(cuerpo, cdn_url))
}

/// Nombre del archivo descargado: quién y cuándo, sin nombres de personas.
pub fn nombre_descarga(g: &Grabacion, c: &RecordingAccessClaims, now: i64) -> String {
    let cuando = time::OffsetDateTime::from_unix_timestamp(now)
        .ok()
        .and_then(|t| {
            t.format(time::macros::format_description!(
                "[year][month][day]T[hour][minute][second]Z"
            ))
            .ok()
        })
        .unwrap_or_default();
    let quien = match &c.panel_user {
        Some(p) if crate::grabacion::id_seguro(p) => format!("panel-{p}"),
        _ => format!("u{}", c.moodle_user_id),
    };
    let que = if g.es_escritorio() { "-examen" } else { "" };
    format!("qawana-{}-intento{}{que}-{quien}-{cuando}.mp4", g.site_id, c.attempt_id)
}

/// `GET /descargar?t=<token>` — redirige al CDN con `response-content-disposition=attachment`.
pub async fn descargar(
    State(s): State<AppState>,
    headers: HeaderMap,
    Query(q): Query<ConToken>,
) -> ApiResult<Response> {
    let (c, g) = entrar(&s, &headers, &q.t, Accion::Download).await?;
    if g.vencida(unix_now()) {
        return Err(ApiError::new(
            StatusCode::GONE,
            "recording_expired",
            estado_legible("vencida"),
        ));
    }
    if g.estado != "lista" {
        return Err(ApiError::conflict("recording_not_ready", estado_legible(&g.estado)));
    }
    let nombre = nombre_descarga(&g, &c, unix_now());
    let disposicion = format!("attachment; filename=\"{nombre}\"");
    let extra = format!(
        "response-content-disposition={}",
        crate::gcs::uri_encode(&disposicion, false)
    );
    let url = cdn::url(&s.0.cfg.cdn_url, &g.objeto_final(), &firma_de(&s, &g), Some(&extra));
    let mut r = StatusCode::FOUND.into_response();
    r.headers_mut().insert(
        header::LOCATION,
        HeaderValue::from_str(&url).map_err(ApiError::internal)?,
    );
    r.headers_mut()
        .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    r.headers_mut()
        .insert(header::REFERRER_POLICY, HeaderValue::from_static("no-referrer"));
    Ok(r)
}
