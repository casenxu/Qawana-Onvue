//! Servidor HTTP del servicio de grabaciones. Variables en `deploy/onvue.env.example`.

use std::sync::Arc;

use qawana_onvue::{config::Config, gcs::Gcs, router, union, AppState, MIGRATOR};

#[tokio::main]
async fn main() {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env().unwrap_or_else(|_| "info,qawana_onvue=debug".into()),
        )
        .init();

    let cfg = Config::from_env();
    let url = std::env::var("DATABASE_URL").expect("DATABASE_URL es obligatoria");
    let db = sqlx::postgres::PgPoolOptions::new()
        .max_connections(10)
        .connect(&url)
        .await
        .unwrap_or_else(|e| panic!("no se pudo conectar a PostgreSQL: {e}"));
    MIGRATOR
        .run(&db)
        .await
        .unwrap_or_else(|e| panic!("no se pudieron aplicar las migraciones: {e}"));
    tokio::fs::create_dir_all(&cfg.work_dir)
        .await
        .unwrap_or_else(|e| panic!("no se pudo crear {}: {e}", cfg.work_dir));

    let almacen = Arc::new(Gcs::new(cfg.bucket.clone(), cfg.bucket_region.clone()));
    let bind = cfg.bind.clone();
    let state = AppState::new(cfg, db, almacen);
    tokio::spawn(union::bucle(state.clone()));

    let listener = tokio::net::TcpListener::bind(&bind)
        .await
        .unwrap_or_else(|e| panic!("no se pudo escuchar en {bind}: {e}"));
    tracing::info!("servicio de grabaciones escuchando en http://{bind}");
    axum::serve(listener, router(state))
        .with_graceful_shutdown(async {
            let mut term =
                tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate()).expect("señal SIGTERM");
            tokio::select! {
                _ = tokio::signal::ctrl_c() => {}
                _ = term.recv() => {}
            }
            tracing::info!("deteniendo el servidor");
        })
        .await
        .expect("servidor");
}
