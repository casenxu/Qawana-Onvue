//! Servicio de grabaciones de la segunda cámara de Qawana (etapa 1).
//!
//! El video nunca pasa por este servidor: el teléfono sube cada parte directo
//! al bucket con una URL firmada, y el CDN entrega el MP4 final. Aquí sólo se
//! firma, se lleva el índice, se aplican permisos y se unen las partes.

pub mod acceso;
pub mod api;
pub mod cdn;
pub mod config;
pub mod error;
pub mod gcs;
pub mod grabacion;
pub mod secretos;
pub mod union;
pub mod ver;

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use axum::http::HeaderMap;
use axum::routing::{get, post, put};
use axum::Router;

use crate::config::Config;
use crate::gcs::Almacen;

#[derive(Clone)]
pub struct AppState(pub Arc<Inner>);

pub struct Inner {
    pub cfg: Config,
    pub db: sqlx::PgPool,
    pub almacen: Arc<dyn Almacen>,
    /// Canjes fallidos por IP (contra la fuerza bruta del código corto).
    pub fallos: Mutex<HashMap<String, Vec<i64>>>,
}

impl AppState {
    pub fn new(cfg: Config, db: sqlx::PgPool, almacen: Arc<dyn Almacen>) -> Self {
        Self(Arc::new(Inner {
            cfg,
            db,
            almacen,
            fallos: Mutex::new(HashMap::new()),
        }))
    }
}

pub static MIGRATOR: sqlx::migrate::Migrator = sqlx::migrate!("./migrations");

pub fn router(state: AppState) -> Router {
    Router::new()
        .route("/salud", get(salud))
        .route("/v1/pairings", post(api::crear_emparejamiento))
        .route("/v1/pairings/claim", post(api::canjear))
        .route("/v1/pairings/{id}", get(api::estado_emparejamiento))
        .route("/v1/pairings/{id}/confirm", post(api::confirmar))
        .route("/v1/recordings", post(api::crear_grabacion_escritorio))
        .route("/v1/recordings/{id}", get(api::estado_grabacion))
        .route("/v1/recordings/{id}/attempt", put(api::fijar_intento_grabacion))
        .route(
            "/v1/recordings/{id}/frame",
            put(api::guardar_encuadre).get(api::ver_encuadre),
        )
        .route("/v1/recordings/{id}/parts", post(api::pedir_parte))
        .route("/v1/recordings/{id}/parts/{n}/done", post(api::parte_subida))
        .route("/v1/recordings/{id}/finish", post(api::cerrar))
        .route("/ver", get(ver::ver))
        .route("/descargar", get(ver::descargar))
        .with_state(state)
}

async fn salud(axum::extract::State(s): axum::extract::State<AppState>) -> (axum::http::StatusCode, &'static str) {
    match sqlx::query("SELECT 1").execute(&s.0.db).await {
        Ok(_) => (axum::http::StatusCode::OK, "ok"),
        Err(_) => (axum::http::StatusCode::SERVICE_UNAVAILABLE, "sin base de datos"),
    }
}

/// Hora del servidor en segundos Unix.
pub fn unix_now() -> i64 {
    time::OffsetDateTime::now_utc().unix_timestamp()
}

/// IP del cliente según nginx (`X-Real-IP`; el servicio sólo escucha en 127.0.0.1).
pub fn ip_cliente(headers: &HeaderMap) -> Option<String> {
    headers
        .get("x-real-ip")
        .or_else(|| headers.get("x-forwarded-for"))
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.split(',').next())
        .map(|v| v.trim().to_string())
        .filter(|v| !v.is_empty())
}

impl Inner {
    const MAX_FALLOS: usize = 20;
    const VENTANA: i64 = 10 * 60;

    /// ¿Esta IP superó el límite de canjes fallidos?
    pub fn bloqueada(&self, ip: &str, now: i64) -> bool {
        let mut f = self.fallos.lock().expect("mutex");
        let v = f.entry(ip.to_string()).or_default();
        v.retain(|t| now - t < Self::VENTANA);
        v.len() >= Self::MAX_FALLOS
    }

    pub fn anotar_fallo(&self, ip: &str, now: i64) {
        let mut f = self.fallos.lock().expect("mutex");
        if f.len() > 10_000 {
            f.retain(|_, v| v.iter().any(|t| now - t < Self::VENTANA));
        }
        f.entry(ip.to_string()).or_default().push(now);
    }
}
