//! Pruebas de punta a punta contra PostgreSQL (cada prueba tiene su base,
//! creada por `sqlx::test` con `DATABASE_URL`) y un bucket simulado en disco.
//! ffmpeg se reemplaza por un script; la prueba con ffmpeg real está marcada
//! `#[ignore]` y se corre en el servidor.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use async_trait::async_trait;
use axum::body::Body;
use axum::http::{Request, StatusCode};
use ed25519_dalek::SigningKey;
use http_body_util::BodyExt;
use qawana_license::ExamSessionClaims;
use qawana_onvue::acceso::{Accion, Fuente, RecordingAccessClaims};
use qawana_onvue::config::Config;
use qawana_onvue::gcs::{Almacen, UrlSubida};
use qawana_onvue::{router, unix_now, AppState};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use sqlx::PgPool;
use tower::ServiceExt;

// ---------------------------------------------------------------------------
// Bucket simulado
// ---------------------------------------------------------------------------

struct BucketLocal(PathBuf);

impl BucketLocal {
    fn ruta(&self, objeto: &str) -> PathBuf {
        self.0.join(objeto)
    }
    /// Lo que haría el teléfono con la URL firmada.
    fn poner(&self, objeto: &str, datos: &[u8]) {
        let p = self.ruta(objeto);
        std::fs::create_dir_all(p.parent().unwrap()).unwrap();
        std::fs::write(p, datos).unwrap();
    }
}

#[async_trait]
impl Almacen for BucketLocal {
    async fn firmar_put(&self, objeto: &str, tipo: &str, max: i64, ttl: i64, now: i64) -> Result<UrlSubida, String> {
        let mut headers = std::collections::BTreeMap::new();
        headers.insert("content-type".into(), tipo.into());
        headers.insert("x-goog-content-length-range".into(), format!("0,{max}"));
        Ok(UrlSubida {
            url: format!("https://storage.googleapis.com/b/{objeto}?X-Goog-Signature=prueba"),
            method: "PUT",
            headers,
            expires_at: now + ttl,
        })
    }
    async fn tamano(&self, objeto: &str) -> Result<Option<i64>, String> {
        Ok(std::fs::metadata(self.ruta(objeto)).ok().map(|m| m.len() as i64))
    }
    async fn descargar(&self, objeto: &str, destino: &Path) -> Result<(), String> {
        std::fs::copy(self.ruta(objeto), destino)
            .map(|_| ())
            .map_err(|e| e.to_string())
    }
    async fn subir(&self, origen: &Path, objeto: &str, _tipo: &str) -> Result<(), String> {
        let p = self.ruta(objeto);
        std::fs::create_dir_all(p.parent().unwrap()).unwrap();
        std::fs::copy(origen, p).map(|_| ()).map_err(|e| e.to_string())
    }
    async fn borrar(&self, objeto: &str) -> Result<(), String> {
        let _ = std::fs::remove_file(self.ruta(objeto));
        Ok(())
    }
}

// ---------------------------------------------------------------------------
// Entorno
// ---------------------------------------------------------------------------

struct Entorno {
    app: axum::Router,
    state: AppState,
    clave: SigningKey,
    bucket: Arc<BucketLocal>,
    _tmp: TempDir,
}

struct TempDir(PathBuf);
impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// ffmpeg y ffprobe falsos: unen las partes con `cat` y crean una miniatura.
fn ffmpeg_falso(dir: &Path) -> String {
    let ffmpeg = dir.join("ffmpeg");
    std::fs::write(
        &ffmpeg,
        "#!/bin/sh\n\
         case \"$*\" in\n\
           *lista.txt*) sed -e \"s/^file '//\" -e \"s/'$//\" lista.txt | xargs cat > final.mp4 ;;\n\
           *) mkdir -p miniaturas && printf jpg > miniaturas/0001.jpg && printf jpg > miniaturas/0002.jpg ;;\n\
         esac\n",
    )
    .unwrap();
    std::fs::write(dir.join("ffprobe"), "#!/bin/sh\necho 30.5\n").unwrap();
    for f in ["ffmpeg", "ffprobe"] {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(dir.join(f), std::fs::Permissions::from_mode(0o755)).unwrap();
    }
    ffmpeg.to_string_lossy().into_owned()
}

fn entorno(db: PgPool) -> Entorno {
    let tmp = std::env::temp_dir().join(format!("onvue-prueba-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(tmp.join("bin")).unwrap();
    let clave = SigningKey::from_bytes(&[9; 32]);
    let cfg = Config {
        saas_keys: vec![clave.verifying_key()],
        cdn_key: qawana_onvue::config::decode_cdn_key("nZtRohdNF9m3cKM24IcK4w==").unwrap(),
        work_dir: tmp.join("trabajo").to_string_lossy().into_owned(),
        ffmpeg: ffmpeg_falso(&tmp.join("bin")),
        ..Config::defaults()
    };
    let bucket = Arc::new(BucketLocal(tmp.join("bucket")));
    let state = AppState::new(cfg, db, bucket.clone());
    Entorno {
        app: router(state.clone()),
        state,
        clave,
        bucket,
        _tmp: TempDir(tmp),
    }
}

impl Entorno {
    fn sesion(&self, session_id: &str, attempt_url: &str) -> String {
        let now = unix_now();
        qawana_license::sign(
            &ExamSessionClaims {
                typ: "exam_session".into(),
                kid: qawana_license::key_id(&self.clave.verifying_key()),
                session_id: session_id.into(),
                institution_id: "inst_1".into(),
                site_id: "site_1".into(),
                moodle_user_id: 42,
                quiz_id: 5,
                attempt_url: attempt_url.into(),
                iat: now,
                exp: now + 3600,
            },
            &self.clave,
        )
    }

    fn acceso(&self, accion: Accion, attempt_id: i64, aud: &str) -> String {
        self.acceso_de(accion, attempt_id, aud, Fuente::Phone)
    }

    fn acceso_de(&self, accion: Accion, attempt_id: i64, aud: &str, source: Fuente) -> String {
        let now = unix_now();
        qawana_license::sign(
            &RecordingAccessClaims {
                typ: "recording_access".into(),
                kid: qawana_license::key_id(&self.clave.verifying_key()),
                jti: uuid::Uuid::new_v4().to_string(),
                aud: aud.into(),
                site_id: "site_1".into(),
                institution_id: "inst_1".into(),
                attempt_id,
                moodle_user_id: 77,
                panel_user: None,
                action: accion,
                source,
                iat: now,
                exp: now + 60,
            },
            &self.clave,
        )
    }

    async fn pedir(&self, metodo: &str, uri: &str, token: Option<&str>, body: Option<Value>) -> (StatusCode, Value) {
        let (st, _, texto) = self.pedir_crudo(metodo, uri, token, body).await;
        (st, serde_json::from_str(&texto).unwrap_or(Value::String(texto)))
    }

    async fn pedir_crudo(
        &self,
        metodo: &str,
        uri: &str,
        token: Option<&str>,
        body: Option<Value>,
    ) -> (StatusCode, axum::http::HeaderMap, String) {
        let mut r = Request::builder()
            .method(metodo)
            .uri(uri)
            .header("x-real-ip", "203.0.113.5");
        if let Some(t) = token {
            r = r.header("authorization", format!("Bearer {t}"));
        }
        let req = match body {
            Some(b) => r
                .header("content-type", "application/json")
                .body(Body::from(b.to_string()))
                .unwrap(),
            None => r.body(Body::empty()).unwrap(),
        };
        let res = self.app.clone().oneshot(req).await.unwrap();
        let st = res.status();
        let h = res.headers().clone();
        let b = res.into_body().collect().await.unwrap().to_bytes();
        (st, h, String::from_utf8_lossy(&b).into_owned())
    }

    /// Empareja un teléfono y devuelve (recording_id, token de grabación, token de sesión).
    async fn emparejar(&self, session_id: &str, attempt_id: i64) -> (String, String, String) {
        let sesion = self.sesion(
            session_id,
            &format!("https://espe.qawana.app/mod/quiz/attempt.php?attempt={attempt_id}&cmid=31"),
        );
        let (st, p) = self
            .pedir(
                "POST",
                "/v1/pairings",
                Some(&sesion),
                Some(json!({"course_id": 7, "cmid": 31, "attempt_id": attempt_id})),
            )
            .await;
        assert_eq!(st, StatusCode::CREATED, "{p}");
        let (st, c) = self
            .pedir(
                "POST",
                "/v1/pairings/claim",
                None,
                Some(json!({"token": p["qr_token"]})),
            )
            .await;
        assert_eq!(st, StatusCode::OK, "{c}");
        let uri = format!("/v1/pairings/{}/confirm", p["pairing_id"].as_str().unwrap());
        let (st, _) = self
            .pedir(
                "POST",
                &uri,
                Some(&sesion),
                Some(json!({"number": c["confirmation_number"]})),
            )
            .await;
        assert_eq!(st, StatusCode::OK);
        (
            c["recording_id"].as_str().unwrap().into(),
            c["recording_token"].as_str().unwrap().into(),
            sesion,
        )
    }

    /// Sube una parte como el teléfono: pide la URL, "sube" y avisa.
    async fn subir_parte(&self, rec: &str, token: &str, n: i32, datos: &[u8]) {
        self.subir_parte_tipo(rec, token, n, datos, "video/webm;codecs=vp8")
            .await
    }

    async fn subir_parte_tipo(&self, rec: &str, token: &str, n: i32, datos: &[u8], tipo: &str) {
        let (st, u) = self
            .pedir(
                "POST",
                &format!("/v1/recordings/{rec}/parts"),
                Some(token),
                Some(json!({"n": n, "content_type": tipo, "bytes": datos.len()})),
            )
            .await;
        assert_eq!(st, StatusCode::OK, "{u}");
        assert_eq!(u["headers"]["content-type"], tipo.split(';').next().unwrap());
        assert!(
            matches!(u["recording_status"].as_str(), Some("grabando" | "cerrando")),
            "{u}"
        );
        self.bucket.poner(u["object"].as_str().unwrap(), datos);
        let sha = hex::encode(Sha256::digest(datos));
        let (st, d) = self
            .pedir(
                "POST",
                &format!("/v1/recordings/{rec}/parts/{n}/done"),
                Some(token),
                Some(json!({"sha256": sha})),
            )
            .await;
        assert_eq!(st, StatusCode::OK, "{d}");
    }
}

// ---------------------------------------------------------------------------
// Pruebas
// ---------------------------------------------------------------------------

#[sqlx::test(migrator = "qawana_onvue::MIGRATOR")]
async fn salud_responde_ok(db: PgPool) {
    let e = entorno(db);
    let (st, _, b) = e.pedir_crudo("GET", "/salud", None, None).await;
    assert_eq!((st, b.as_str()), (StatusCode::OK, "ok"));
}

#[sqlx::test(migrator = "qawana_onvue::MIGRATOR")]
async fn flujo_completo_hasta_el_mp4(db: PgPool) {
    let e = entorno(db.clone());
    let (rec, token, sesion) = e.emparejar("exs_1", 900).await;

    e.subir_parte(&rec, &token, 1, b"parte-1").await;
    e.subir_parte(&rec, &token, 2, b"parte-2").await;
    e.subir_parte(&rec, &token, 3, b"parte-3").await;

    // Repetir el aviso con el mismo hash es idempotente; otra parte igual no.
    let sha = hex::encode(Sha256::digest(b"parte-1"));
    let (st, _) = e
        .pedir(
            "POST",
            &format!("/v1/recordings/{rec}/parts/1/done"),
            Some(&token),
            Some(json!({"sha256": sha})),
        )
        .await;
    assert_eq!(st, StatusCode::OK);
    let (st, err) = e
        .pedir(
            "POST",
            &format!("/v1/recordings/{rec}/parts"),
            Some(&token),
            Some(json!({"n": 1, "content_type": "video/webm", "bytes": 10})),
        )
        .await;
    assert_eq!(
        (st, err["title"].as_str()),
        (StatusCode::CONFLICT, Some("part_already_uploaded"))
    );

    let (st, f) = e
        .pedir("POST", &format!("/v1/recordings/{rec}/finish"), Some(&sesion), None)
        .await;
    assert_eq!((st, f["status"].as_str()), (StatusCode::OK, Some("cerrando")));

    let id = uuid::Uuid::parse_str(&rec).unwrap();
    assert_eq!(
        qawana_onvue::union::procesar_ya(&e.state, id).await.as_deref(),
        Some("lista")
    );

    let carpeta = "sitios/site_1/cursos/7/cuestionarios/31/sesiones/exs_1";
    let final_mp4 = std::fs::read(e.bucket.ruta(&format!("{carpeta}/final.mp4"))).unwrap();
    assert_eq!(final_mp4, b"parte-1parte-2parte-3");
    let m: Value =
        serde_json::from_slice(&std::fs::read(e.bucket.ruta(&format!("{carpeta}/manifiesto.json"))).unwrap()).unwrap();
    assert_eq!(m["partes"].as_array().unwrap().len(), 3);
    assert_eq!(m["final"]["sha256"], hex::encode(Sha256::digest(&final_mp4)));
    assert_eq!(m["final"]["duracion_seg"], 30.5);
    assert_eq!(m["miniaturas"].as_array().unwrap().len(), 2);
    assert_eq!(m["moodle_user_id"], 42);
    assert!(e.bucket.ruta(&format!("{carpeta}/miniaturas/0002.jpg")).exists());

    let (st, g) = e
        .pedir("GET", &format!("/v1/recordings/{rec}"), Some(&sesion), None)
        .await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(g["status"], "lista");
    assert_eq!(g["parts_uploaded"], 3);
    assert_eq!(g["gaps"], json!([]));

    // Cerrada: ya no se aceptan partes.
    let (st, _) = e
        .pedir(
            "POST",
            &format!("/v1/recordings/{rec}/parts"),
            Some(&token),
            Some(json!({"n": 4, "content_type": "video/mp4", "bytes": 10})),
        )
        .await;
    assert_eq!(st, StatusCode::CONFLICT);
}

#[sqlx::test(migrator = "qawana_onvue::MIGRATOR")]
async fn huecos_cuando_faltan_partes(db: PgPool) {
    let e = entorno(db);
    let (rec, token, sesion) = e.emparejar("exs_2", 901).await;
    for n in [1, 2, 5] {
        e.subir_parte(&rec, &token, n, format!("p{n}").as_bytes()).await;
    }
    e.pedir("POST", &format!("/v1/recordings/{rec}/finish"), Some(&token), None)
        .await;
    let id = uuid::Uuid::parse_str(&rec).unwrap();
    assert_eq!(
        qawana_onvue::union::procesar_ya(&e.state, id).await.as_deref(),
        Some("lista")
    );
    let (_, g) = e
        .pedir("GET", &format!("/v1/recordings/{rec}"), Some(&sesion), None)
        .await;
    let huecos = g["gaps"].as_array().unwrap();
    assert_eq!(huecos.len(), 1);
    assert_eq!(huecos[0]["tipo"], "sin_video");
    assert_eq!(huecos[0]["partes"], json!([3, 4]));
}

#[sqlx::test(migrator = "qawana_onvue::MIGRATOR")]
async fn sin_partes_queda_sin_grabacion(db: PgPool) {
    let e = entorno(db);
    let (rec, _, sesion) = e.emparejar("exs_3", 902).await;
    e.pedir("POST", &format!("/v1/recordings/{rec}/finish"), Some(&sesion), None)
        .await;
    let id = uuid::Uuid::parse_str(&rec).unwrap();
    assert_eq!(
        qawana_onvue::union::procesar_ya(&e.state, id).await.as_deref(),
        Some("sin_grabacion")
    );
}

#[sqlx::test(migrator = "qawana_onvue::MIGRATOR")]
async fn emparejamiento_por_codigo_de_un_solo_uso(db: PgPool) {
    let e = entorno(db);
    let sesion = e.sesion("exs_4", "");
    let (_, p) = e
        .pedir(
            "POST",
            "/v1/pairings",
            Some(&sesion),
            Some(json!({"course_id": 7, "cmid": 31, "attempt_id": 903})),
        )
        .await;
    assert!(p["qr_url"]
        .as_str()
        .unwrap()
        .starts_with("https://mobile.qawana.app/segunda-camara#t="));
    let codigo = p["code"].as_str().unwrap().to_lowercase().replace('-', " ");
    let (st, c) = e
        .pedir("POST", "/v1/pairings/claim", None, Some(json!({"code": codigo})))
        .await;
    assert_eq!(st, StatusCode::OK, "{c}");
    assert_eq!(c["confirmation_number"].as_str().unwrap().len(), 4);
    // El QR del mismo emparejamiento ya no sirve.
    let (st, _) = e
        .pedir(
            "POST",
            "/v1/pairings/claim",
            None,
            Some(json!({"token": p["qr_token"]})),
        )
        .await;
    assert_eq!(st, StatusCode::GONE);

    let uri = format!("/v1/pairings/{}", p["pairing_id"].as_str().unwrap());
    let (_, est) = e.pedir("GET", &uri, Some(&sesion), None).await;
    assert_eq!(est["status"], "canjeado");
}

#[sqlx::test(migrator = "qawana_onvue::MIGRATOR")]
async fn sin_confirmar_no_se_sube_y_el_numero_tiene_limite(db: PgPool) {
    let e = entorno(db);
    let sesion = e.sesion("exs_5", "");
    let (_, p) = e
        .pedir(
            "POST",
            "/v1/pairings",
            Some(&sesion),
            Some(json!({"course_id": 7, "cmid": 31, "attempt_id": 904})),
        )
        .await;
    let (_, c) = e
        .pedir(
            "POST",
            "/v1/pairings/claim",
            None,
            Some(json!({"token": p["qr_token"]})),
        )
        .await;
    let rec = c["recording_id"].as_str().unwrap();
    let token = c["recording_token"].as_str().unwrap();
    let (st, err) = e
        .pedir(
            "POST",
            &format!("/v1/recordings/{rec}/parts"),
            Some(token),
            Some(json!({"n": 1, "content_type": "video/mp4", "bytes": 10})),
        )
        .await;
    assert_eq!(
        (st, err["title"].as_str()),
        (StatusCode::CONFLICT, Some("pairing_unconfirmed"))
    );

    let correcto: u32 = c["confirmation_number"].as_str().unwrap().parse().unwrap();
    let malo = format!("{:04}", (correcto + 1) % 10_000);
    let uri = format!("/v1/pairings/{}/confirm", p["pairing_id"].as_str().unwrap());
    for _ in 0..4 {
        let (st, _) = e
            .pedir("POST", &uri, Some(&sesion), Some(json!({"number": malo})))
            .await;
        assert_eq!(st, StatusCode::UNPROCESSABLE_ENTITY);
    }
    let (st, err) = e
        .pedir("POST", &uri, Some(&sesion), Some(json!({"number": malo})))
        .await;
    assert_eq!(
        (st, err["title"].as_str()),
        (StatusCode::CONFLICT, Some("pairing_cancelled"))
    );
    let (st, _) = e
        .pedir(
            "POST",
            &uri,
            Some(&sesion),
            Some(json!({"number": c["confirmation_number"]})),
        )
        .await;
    assert_eq!(st, StatusCode::CONFLICT);
}

#[sqlx::test(migrator = "qawana_onvue::MIGRATOR")]
async fn otra_sesion_no_puede_confirmar_ni_ver(db: PgPool) {
    let e = entorno(db);
    let (rec, _, _) = e.emparejar("exs_6", 905).await;
    let ajena = e.sesion("exs_otra", "");
    let (st, _) = e
        .pedir("GET", &format!("/v1/recordings/{rec}"), Some(&ajena), None)
        .await;
    assert_eq!(st, StatusCode::FORBIDDEN);
    let (st, _) = e
        .pedir("GET", &format!("/v1/recordings/{rec}"), Some("qw1.basura.x"), None)
        .await;
    assert_eq!(st, StatusCode::UNAUTHORIZED);
}

#[sqlx::test(migrator = "qawana_onvue::MIGRATOR")]
async fn el_intento_debe_coincidir_con_la_sesion(db: PgPool) {
    let e = entorno(db);
    let sesion = e.sesion(
        "exs_7",
        "https://espe.qawana.app/mod/quiz/attempt.php?attempt=1000&cmid=31",
    );
    let (st, _) = e
        .pedir(
            "POST",
            "/v1/pairings",
            Some(&sesion),
            Some(json!({"course_id": 7, "cmid": 31, "attempt_id": 999})),
        )
        .await;
    assert_eq!(st, StatusCode::FORBIDDEN);
}

#[sqlx::test(migrator = "qawana_onvue::MIGRATOR")]
async fn el_intento_sale_del_token_de_sesion(db: PgPool) {
    let e = entorno(db);
    // Token del SaaS desde el 2026-12-10: trae cmid y attempt_id.
    let now = unix_now();
    let mut claims = serde_json::to_value(ExamSessionClaims {
        typ: "exam_session".into(),
        kid: qawana_license::key_id(&e.clave.verifying_key()),
        session_id: "exs_8".into(),
        institution_id: "inst_1".into(),
        site_id: "site_1".into(),
        moodle_user_id: 42,
        quiz_id: 5,
        attempt_url: "https://espe.qawana.app/mod/quiz/view.php?id=31".into(),
        iat: now,
        exp: now + 3600,
    })
    .unwrap();
    claims["cmid"] = json!(31);
    claims["attempt_id"] = json!(1200);
    let sesion = qawana_license::sign(&claims, &e.clave);

    // La app ya no tiene que mandarlos, y si los manda deben coincidir.
    let (st, _) = e
        .pedir(
            "POST",
            "/v1/pairings",
            Some(&sesion),
            Some(json!({"course_id": 7, "cmid": 31, "attempt_id": 1201})),
        )
        .await;
    assert_eq!(st, StatusCode::FORBIDDEN);
    let (st, p) = e
        .pedir("POST", "/v1/pairings", Some(&sesion), Some(json!({"course_id": 7})))
        .await;
    assert_eq!(st, StatusCode::CREATED, "{p}");
    let (cmid, attempt): (i64, i64) =
        sqlx::query_as("SELECT cmid, attempt_id FROM grabaciones WHERE session_id = 'exs_8'")
            .fetch_one(&e.state.0.db)
            .await
            .unwrap();
    assert_eq!((cmid, attempt), (31, 1200));

    // Token viejo sin ids en la URL: la app tiene que mandar al menos el cmid.
    let viejo = e.sesion("exs_9", "");
    let (st, _) = e
        .pedir("POST", "/v1/pairings", Some(&viejo), Some(json!({"course_id": 7})))
        .await;
    assert_eq!(st, StatusCode::BAD_REQUEST);
}

#[sqlx::test(migrator = "qawana_onvue::MIGRATOR")]
async fn el_intento_se_fija_despues_de_emparejar(db: PgPool) {
    let e = entorno(db);
    // Como hoy: el lanzamiento trae view.php y el intento aún no existe.
    let sesion = e.sesion("exs_10", "https://espe.qawana.app/mod/quiz/view.php?id=31");
    let (st, p) = e
        .pedir(
            "POST",
            "/v1/pairings",
            Some(&sesion),
            Some(json!({"course_id": 7, "cmid": 31})),
        )
        .await;
    assert_eq!(st, StatusCode::CREATED, "{p}");
    let rec = p["recording_id"].as_str().unwrap().to_string();
    let uri = format!("/v1/recordings/{rec}/attempt");

    let (st, r) = e
        .pedir("PUT", &uri, Some(&sesion), Some(json!({"attempt_id": 1300})))
        .await;
    assert_eq!(st, StatusCode::OK, "{r}");
    // Repetirlo es idempotente; cambiarlo, no.
    let (st, _) = e
        .pedir("PUT", &uri, Some(&sesion), Some(json!({"attempt_id": 1300})))
        .await;
    assert_eq!(st, StatusCode::OK);
    let (st, _) = e
        .pedir("PUT", &uri, Some(&sesion), Some(json!({"attempt_id": 1301})))
        .await;
    assert_eq!(st, StatusCode::CONFLICT);
    // Otra sesión no puede fijarlo ni, con el examen ya cerrado, tomar el mismo intento.
    e.pedir("POST", &format!("/v1/recordings/{rec}/finish"), Some(&sesion), None)
        .await;
    let otra = e.sesion("exs_11", "");
    let (st, _) = e
        .pedir("PUT", &uri, Some(&otra), Some(json!({"attempt_id": 1300})))
        .await;
    assert_eq!(st, StatusCode::FORBIDDEN);
    let (st, _) = e
        .pedir(
            "POST",
            "/v1/pairings",
            Some(&otra),
            Some(json!({"course_id": 7, "cmid": 31, "attempt_id": 1300})),
        )
        .await;
    assert_eq!(st, StatusCode::CONFLICT);

    let (attempt,): (Option<i64>,) = sqlx::query_as("SELECT attempt_id FROM grabaciones WHERE id = $1::uuid")
        .bind(&rec)
        .fetch_one(&e.state.0.db)
        .await
        .unwrap();
    assert_eq!(attempt, Some(1300));
}

#[sqlx::test(migrator = "qawana_onvue::MIGRATOR")]
async fn limite_de_canjes_fallidos(db: PgPool) {
    let e = entorno(db);
    for _ in 0..20 {
        let (st, _) = e
            .pedir("POST", "/v1/pairings/claim", None, Some(json!({"code": "AAAA-BBBB"})))
            .await;
        assert_eq!(st, StatusCode::GONE);
    }
    let (st, _) = e
        .pedir("POST", "/v1/pairings/claim", None, Some(json!({"code": "AAAA-BBBB"})))
        .await;
    assert_eq!(st, StatusCode::TOO_MANY_REQUESTS);
}

#[sqlx::test(migrator = "qawana_onvue::MIGRATOR")]
async fn ver_y_descargar_con_auditoria(db: PgPool) {
    let e = entorno(db.clone());
    let (rec, token, _) = e.emparejar("exs_8", 906).await;
    e.subir_parte(&rec, &token, 1, b"video").await;

    // Antes de estar lista, /ver explica el estado.
    let t = e.acceso(Accion::View, 906, "https://onvue.qawana.app");
    let (st, _, html) = e.pedir_crudo("GET", &format!("/ver?t={t}"), None, None).await;
    assert_eq!(st, StatusCode::OK);
    assert!(html.contains("en curso"), "{html}");

    e.pedir("POST", &format!("/v1/recordings/{rec}/finish"), Some(&token), None)
        .await;
    qawana_onvue::union::procesar_ya(&e.state, uuid::Uuid::parse_str(&rec).unwrap()).await;

    let t = e.acceso(Accion::View, 906, "https://onvue.qawana.app/");
    let (st, h, html) = e.pedir_crudo("GET", &format!("/ver?t={t}"), None, None).await;
    assert_eq!(st, StatusCode::OK);
    assert!(html.contains(
        "https://video.qawana.app/sitios/site_1/cursos/7/cuestionarios/31/sesiones/exs_8/final.mp4?URLPrefix="
    ));
    assert!(html.contains("KeyName=onvue-key-1"));
    assert_eq!(h["referrer-policy"], "no-referrer");
    assert_eq!(h["cache-control"], "no-store");
    // Un solo uso.
    let (st, err) = e.pedir("GET", &format!("/ver?t={t}"), None, None).await;
    assert_eq!(
        (st, err["title"].as_str()),
        (StatusCode::UNAUTHORIZED, Some("token_used"))
    );

    // Un token de vista no sirve para descargar.
    let t = e.acceso(Accion::View, 906, "https://onvue.qawana.app");
    let (st, _) = e.pedir("GET", &format!("/descargar?t={t}"), None, None).await;
    assert_eq!(st, StatusCode::FORBIDDEN);
    // Un token para otro servicio tampoco.
    let t = e.acceso(Accion::Download, 906, "https://otro.qawana.app");
    let (st, _) = e.pedir("GET", &format!("/descargar?t={t}"), None, None).await;
    assert_eq!(st, StatusCode::FORBIDDEN);

    let t = e.acceso(Accion::Download, 906, "https://onvue.qawana.app");
    let (st, h, _) = e.pedir_crudo("GET", &format!("/descargar?t={t}"), None, None).await;
    assert_eq!(st, StatusCode::FOUND);
    let loc = h["location"].to_str().unwrap();
    assert!(
        loc.contains(
            "final.mp4?response-content-disposition=attachment%3B%20filename%3D%22qawana-site_1-intento906-u77-"
        ),
        "{loc}"
    );
    assert!(loc.contains("&URLPrefix="));

    let filas: Vec<(String, i64, Option<String>)> =
        sqlx::query_as("SELECT accion, moodle_user_id, ip FROM auditoria ORDER BY id")
            .fetch_all(&db)
            .await
            .unwrap();
    assert_eq!(
        filas,
        vec![
            ("view".into(), 77, Some("203.0.113.5".into())),
            ("view".into(), 77, Some("203.0.113.5".into())),
            ("download".into(), 77, Some("203.0.113.5".into())),
        ]
    );
}

#[sqlx::test(migrator = "qawana_onvue::MIGRATOR")]
async fn ver_un_intento_sin_grabacion(db: PgPool) {
    let e = entorno(db);
    let t = e.acceso(Accion::View, 12345, "https://onvue.qawana.app");
    let (st, _, html) = e.pedir_crudo("GET", &format!("/ver?t={t}"), None, None).await;
    assert_eq!(st, StatusCode::NOT_FOUND);
    assert!(html.contains("No hay grabación lateral"), "página para el docente");
}

/// Con ffmpeg real: genera tres partes WebM de 2 s y las une. Se corre en el
/// servidor con `cargo test -- --ignored ffmpeg_real`.
#[sqlx::test(migrator = "qawana_onvue::MIGRATOR")]
#[ignore = "necesita ffmpeg y ffprobe instalados"]
async fn ffmpeg_real(db: PgPool) {
    let mut e = entorno(db.clone());
    let mut cfg = e.state.0.cfg.clone();
    cfg.ffmpeg = "ffmpeg".into();
    e.state = AppState::new(cfg, db, e.bucket.clone());
    e.app = router(e.state.clone());
    let (rec, token, _) = e.emparejar("exs_ff", 907).await;
    let tmp = std::env::temp_dir().join(format!("onvue-ff-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&tmp).unwrap();
    for n in 1..=3 {
        let salida = tmp.join(format!("{n}.webm"));
        let ok = std::process::Command::new("ffmpeg")
            .args([
                "-hide_banner",
                "-loglevel",
                "error",
                "-f",
                "lavfi",
                "-i",
                "testsrc=size=640x360:rate=15",
                "-t",
                "2",
            ])
            .args(["-c:v", "libvpx", "-b:v", "300k"])
            .arg(&salida)
            .status()
            .unwrap();
        assert!(ok.success());
        e.subir_parte(&rec, &token, n, &std::fs::read(&salida).unwrap()).await;
    }
    e.pedir("POST", &format!("/v1/recordings/{rec}/finish"), Some(&token), None)
        .await;
    let estado = qawana_onvue::union::procesar_ya(&e.state, uuid::Uuid::parse_str(&rec).unwrap()).await;
    let _ = std::fs::remove_dir_all(&tmp);
    assert_eq!(estado.as_deref(), Some("lista"));
    let (dur,): (Option<f64>,) = sqlx::query_as("SELECT duracion_seg FROM grabaciones")
        .fetch_one(&e.state.0.db)
        .await
        .unwrap();
    assert!((5.0..7.0).contains(&dur.unwrap()), "{dur:?}");
}

#[sqlx::test(migrator = "qawana_onvue::MIGRATOR")]
async fn foto_del_encuadre_del_telefono_a_la_app(db: PgPool) {
    let e = entorno(db);
    let (rec, token, sesion) = e.emparejar("exs_20", 2000).await;
    let uri = format!("/v1/recordings/{rec}/frame");
    let enviar = |cuerpo: Vec<u8>, tok: String| {
        let app = e.app.clone();
        let uri = uri.clone();
        async move {
            let req = Request::builder()
                .method("PUT")
                .uri(uri)
                .header("authorization", format!("Bearer {tok}"))
                .header("content-type", "image/jpeg")
                .body(Body::from(cuerpo))
                .unwrap();
            app.oneshot(req).await.unwrap().status()
        }
    };
    // Aún no hay foto.
    let (st, _) = e.pedir("GET", &uri, Some(&sesion), None).await;
    assert_eq!(st, StatusCode::NOT_FOUND);
    // Sólo JPEG, sólo el teléfono y de tamaño acotado.
    assert_eq!(
        enviar(b"no es jpeg".to_vec(), token.clone()).await,
        StatusCode::UNSUPPORTED_MEDIA_TYPE
    );
    assert_eq!(
        enviar(vec![0xFF, 0xD8, 0xFF, 0], sesion.clone()).await,
        StatusCode::UNAUTHORIZED
    );
    let mut grande = vec![0xFF, 0xD8, 0xFF];
    grande.resize(70_000, 0);
    assert_eq!(enviar(grande, token.clone()).await, StatusCode::PAYLOAD_TOO_LARGE);
    let jpeg = vec![0xFF, 0xD8, 0xFF, 0xE0, 1, 2, 3];
    assert_eq!(enviar(jpeg.clone(), token.clone()).await, StatusCode::NO_CONTENT);

    let (st, h, cuerpo) = e.pedir_crudo("GET", &uri, Some(&sesion), None).await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(h["content-type"], "image/jpeg");
    // El cuerpo se lee como texto (con reemplazos), así que sólo se compara el final ASCII.
    assert!(cuerpo.ends_with("\u{1}\u{2}\u{3}"));
    assert!(h.contains_key("x-frame-time"));
    // Otra sesión no la ve.
    let otra = e.sesion("exs_21", "");
    let (st, _) = e.pedir("GET", &uri, Some(&otra), None).await;
    assert_eq!(st, StatusCode::FORBIDDEN);
}

/// Perfil Laboratorio (Casen, 2026-12-18): la app de escritorio graba todo el examen con su
/// propio token, sin teléfono; el video queda debajo de `escritorio/`, las partes se borran al
/// unir, vence a los 30 días y se ve y descarga con un token `source: desktop`.
#[sqlx::test(migrator = "qawana_onvue::MIGRATOR")]
async fn grabacion_del_computador_para_laboratorio(db: PgPool) {
    let e = entorno(db.clone());
    let sesion = e.sesion("exs_lab", "https://espe.qawana.app/mod/quiz/view.php?id=31");

    // Sin token de sesión, no.
    let (st, _) = e
        .pedir(
            "POST",
            "/v1/recordings",
            None,
            Some(json!({"course_id": 7, "cmid": 31})),
        )
        .await;
    assert_eq!(st, StatusCode::UNAUTHORIZED);

    let (st, r) = e
        .pedir(
            "POST",
            "/v1/recordings",
            Some(&sesion),
            Some(json!({"course_id": 7, "cmid": 31})),
        )
        .await;
    assert_eq!(st, StatusCode::CREATED, "{r}");
    assert_eq!(r["next_part"], 1);
    assert_eq!(r["retention_days"], 30);
    let rec = r["recording_id"].as_str().unwrap().to_string();
    let token = r["recording_token"].as_str().unwrap().to_string();
    assert!(
        r["token_expires_at"].as_i64().unwrap() - unix_now() > 11 * 3600,
        "12 h para subir lo pendiente"
    );

    e.subir_parte_tipo(&rec, &token, 1, b"escritorio-1", "video/mp4;codecs=avc1,mp4a.40.2")
        .await;
    e.subir_parte_tipo(&rec, &token, 2, b"escritorio-2", "video/mp4").await;

    // La app se reinicia: misma grabación, sigue en la parte 3 y el token viejo deja de valer.
    let (st, r2) = e
        .pedir(
            "POST",
            "/v1/recordings",
            Some(&sesion),
            Some(json!({"course_id": 7, "cmid": 31})),
        )
        .await;
    assert_eq!(st, StatusCode::CREATED, "{r2}");
    assert_eq!(r2["recording_id"], rec.as_str());
    assert_eq!(r2["next_part"], 3);
    let token2 = r2["recording_token"].as_str().unwrap().to_string();
    let (st, _) = e
        .pedir(
            "POST",
            &format!("/v1/recordings/{rec}/parts"),
            Some(&token),
            Some(json!({"n": 3, "content_type": "video/mp4", "bytes": 5})),
        )
        .await;
    assert_eq!(st, StatusCode::UNAUTHORIZED);
    e.subir_parte_tipo(&rec, &token2, 3, b"escritorio-3", "video/mp4").await;

    // El intento llega al empezar el examen.
    let (st, _) = e
        .pedir(
            "PUT",
            &format!("/v1/recordings/{rec}/attempt"),
            Some(&sesion),
            Some(json!({"attempt_id": 950})),
        )
        .await;
    assert_eq!(st, StatusCode::OK);

    // La segunda cámara de la misma sesión es otra grabación.
    let (st, p) = e
        .pedir(
            "POST",
            "/v1/pairings",
            Some(&sesion),
            Some(json!({"course_id": 7, "cmid": 31, "attempt_id": 950})),
        )
        .await;
    assert_eq!(st, StatusCode::CREATED, "{p}");
    assert_ne!(p["recording_id"], rec.as_str());

    // Cierra con su token de grabación (el de sesión puede haber vencido).
    let (st, f) = e
        .pedir("POST", &format!("/v1/recordings/{rec}/finish"), Some(&token2), None)
        .await;
    assert_eq!((st, f["status"].as_str()), (StatusCode::OK, Some("cerrando")));
    let id = uuid::Uuid::parse_str(&rec).unwrap();
    assert_eq!(
        qawana_onvue::union::procesar_ya(&e.state, id).await.as_deref(),
        Some("lista")
    );

    let carpeta = "escritorio/sitios/site_1/cursos/7/cuestionarios/31/sesiones/exs_lab";
    let final_mp4 = std::fs::read(e.bucket.ruta(&format!("{carpeta}/final.mp4"))).unwrap();
    assert_eq!(final_mp4, b"escritorio-1escritorio-2escritorio-3");
    assert!(
        !e.bucket.ruta(&format!("{carpeta}/partes/000001.mp4")).exists(),
        "partes borradas"
    );
    let m: Value =
        serde_json::from_slice(&std::fs::read(e.bucket.ruta(&format!("{carpeta}/manifiesto.json"))).unwrap()).unwrap();
    assert_eq!(
        (m["fuente"].as_str(), m["con_audio"].as_bool()),
        (Some("escritorio"), Some(true))
    );
    assert_eq!(m["partes"].as_array().unwrap().len(), 3);

    let (vence, dias): (Option<time::OffsetDateTime>, Option<i32>) =
        sqlx::query_as("SELECT vence_en, retencion_dias FROM grabaciones WHERE id = $1")
            .bind(id)
            .fetch_one(&db)
            .await
            .unwrap();
    assert_eq!(dias, Some(30));
    let dias_reales = (vence.unwrap().unix_timestamp() - unix_now()) as f64 / 86_400.0;
    assert!((29.9..=30.1).contains(&dias_reales), "{dias_reales}");

    // El token del teléfono (sin `source`) no abre la grabación del computador.
    let t = e.acceso(Accion::View, 950, "https://onvue.qawana.app");
    let (st, _, html) = e.pedir_crudo("GET", &format!("/ver?t={t}"), None, None).await;
    assert_eq!(st, StatusCode::OK);
    assert!(
        html.contains("no está disponible") || html.contains("Grabación lateral"),
        "{html}"
    );
    assert!(!html.contains("escritorio/"), "no muestra el video del computador");

    let t = e.acceso_de(Accion::View, 950, "https://onvue.qawana.app", Fuente::Desktop);
    let (st, _, html) = e.pedir_crudo("GET", &format!("/ver?t={t}"), None, None).await;
    assert_eq!(st, StatusCode::OK);
    assert!(html.contains("Grabación del examen"), "{html}");

    // Desde una incidencia: el reproductor empieza en ese segundo.
    let t = e.acceso_de(Accion::View, 950, "https://onvue.qawana.app", Fuente::Desktop);
    let (st, _, html) = e.pedir_crudo("GET", &format!("/ver?t={t}&at=1"), None, None).await;
    assert_eq!(st, StatusCode::OK);
    assert!(html.contains("#t=1\"") && html.contains("minuto 0:01"), "{html}");
    assert!(
        html.contains(&format!("https://video.qawana.app/{carpeta}/final.mp4?URLPrefix=")),
        "{html}"
    );
    assert!(html.contains("Se borra el"), "{html}");

    let t = e.acceso_de(Accion::Download, 950, "https://onvue.qawana.app", Fuente::Desktop);
    let (st, h, _) = e.pedir_crudo("GET", &format!("/descargar?t={t}"), None, None).await;
    assert_eq!(st, StatusCode::FOUND);
    assert!(h["location"].to_str().unwrap().contains("intento950-examen-u77-"));

    // A los 30 días se borra del bucket y queda vencida.
    sqlx::query("UPDATE grabaciones SET vence_en = now() - interval '1 minute' WHERE id = $1")
        .bind(id)
        .execute(&db)
        .await
        .unwrap();
    let t = e.acceso_de(Accion::Download, 950, "https://onvue.qawana.app", Fuente::Desktop);
    let (st, err) = e.pedir("GET", &format!("/descargar?t={t}"), None, None).await;
    assert_eq!(
        (st, err["title"].as_str()),
        (StatusCode::GONE, Some("recording_expired"))
    );
    assert_eq!(qawana_onvue::union::vencer(&e.state).await, 1);
    assert!(!e.bucket.ruta(&format!("{carpeta}/final.mp4")).exists());
    assert!(!e.bucket.ruta(&format!("{carpeta}/miniaturas/0001.jpg")).exists());
    let t = e.acceso_de(Accion::View, 950, "https://onvue.qawana.app", Fuente::Desktop);
    let (_, _, html) = e.pedir_crudo("GET", &format!("/ver?t={t}"), None, None).await;
    assert!(html.contains("venció"), "{html}");

    // Una sesión cerrada no recibe una grabación nueva.
    let (st, err) = e
        .pedir(
            "POST",
            "/v1/recordings",
            Some(&sesion),
            Some(json!({"course_id": 7, "cmid": 31})),
        )
        .await;
    assert_eq!(
        (st, err["title"].as_str()),
        (StatusCode::CONFLICT, Some("recording_closed"))
    );
}

#[sqlx::test(migrator = "qawana_onvue::MIGRATOR")]
async fn ver_un_intento_sin_grabacion_del_computador(db: PgPool) {
    let e = entorno(db);
    let t = e.acceso_de(Accion::View, 12345, "https://onvue.qawana.app", Fuente::Desktop);
    let (st, _, html) = e.pedir_crudo("GET", &format!("/ver?t={t}"), None, None).await;
    assert_eq!(st, StatusCode::NOT_FOUND);
    assert!(html.contains("No hay grabación del examen"), "{html}");
}

/// Con ffmpeg real: tres partes MP4 (H.264 + AAC) como las del computador se unen con audio.
#[sqlx::test(migrator = "qawana_onvue::MIGRATOR")]
#[ignore = "necesita ffmpeg y ffprobe instalados"]
async fn ffmpeg_real_computador_con_audio(db: PgPool) {
    let mut e = entorno(db.clone());
    let mut cfg = e.state.0.cfg.clone();
    cfg.ffmpeg = "ffmpeg".into();
    e.state = AppState::new(cfg, db, e.bucket.clone());
    e.app = router(e.state.clone());
    let sesion = e.sesion(
        "exs_ffa",
        "https://espe.qawana.app/mod/quiz/attempt.php?attempt=908&cmid=31",
    );
    let (st, r) = e
        .pedir("POST", "/v1/recordings", Some(&sesion), Some(json!({"course_id": 7})))
        .await;
    assert_eq!(st, StatusCode::CREATED, "{r}");
    let (rec, token) = (
        r["recording_id"].as_str().unwrap().to_string(),
        r["recording_token"].as_str().unwrap().to_string(),
    );
    let tmp = std::env::temp_dir().join(format!("onvue-ffa-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&tmp).unwrap();
    for n in 1..=3 {
        let salida = tmp.join(format!("{n}.mp4"));
        let ok = std::process::Command::new("ffmpeg")
            .args([
                "-hide_banner",
                "-loglevel",
                "error",
                "-f",
                "lavfi",
                "-i",
                "testsrc=size=640x480:rate=15",
            ])
            .args(["-f", "lavfi", "-i", "sine=frequency=440:sample_rate=48000", "-t", "2"])
            .args(["-c:v", "libx264", "-b:v", "400k", "-c:a", "aac", "-b:a", "48k"])
            .arg(&salida)
            .status()
            .unwrap();
        assert!(ok.success());
        e.subir_parte_tipo(&rec, &token, n, &std::fs::read(&salida).unwrap(), "video/mp4")
            .await;
    }
    e.pedir("POST", &format!("/v1/recordings/{rec}/finish"), Some(&token), None)
        .await;
    let estado = qawana_onvue::union::procesar_ya(&e.state, uuid::Uuid::parse_str(&rec).unwrap()).await;
    assert_eq!(estado.as_deref(), Some("lista"));
    let final_mp4 = e
        .bucket
        .ruta("escritorio/sitios/site_1/cursos/7/cuestionarios/31/sesiones/exs_ffa/final.mp4");
    let out = std::process::Command::new("ffprobe")
        .args([
            "-v",
            "error",
            "-show_entries",
            "stream=codec_type,height",
            "-of",
            "csv=p=0",
        ])
        .arg(&final_mp4)
        .output()
        .unwrap();
    let _ = std::fs::remove_dir_all(&tmp);
    let streams = String::from_utf8_lossy(&out.stdout);
    assert!(streams.contains("video,480"), "{streams}");
    assert!(streams.contains("audio"), "{streams}");
}

/// Con ffmpeg real: la pantalla del perfil «Solo Monitor» (sin audio) queda legible, no a 480p.
#[sqlx::test(migrator = "qawana_onvue::MIGRATOR")]
#[ignore = "necesita ffmpeg y ffprobe instalados"]
async fn ffmpeg_real_pantalla_del_computador(db: PgPool) {
    let mut e = entorno(db.clone());
    let mut cfg = e.state.0.cfg.clone();
    cfg.ffmpeg = "ffmpeg".into();
    e.state = AppState::new(cfg, db, e.bucket.clone());
    e.app = router(e.state.clone());
    let sesion = e.sesion(
        "exs_ffp",
        "https://espe.qawana.app/mod/quiz/attempt.php?attempt=909&cmid=31",
    );
    let pedido = json!({"course_id": 7, "audio": false});
    let (st, r) = e.pedir("POST", "/v1/recordings", Some(&sesion), Some(pedido)).await;
    assert_eq!(st, StatusCode::CREATED, "{r}");
    let (rec, token) = (
        r["recording_id"].as_str().unwrap().to_string(),
        r["recording_token"].as_str().unwrap().to_string(),
    );
    let tmp = std::env::temp_dir().join(format!("onvue-ffp-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&tmp).unwrap();
    for n in 1..=2 {
        let salida = tmp.join(format!("{n}.mp4"));
        let ok = std::process::Command::new("ffmpeg")
            .args(["-hide_banner", "-loglevel", "error", "-f", "lavfi"])
            .args(["-i", "testsrc=size=1600x1000:rate=5", "-t", "2"])
            .args(["-c:v", "libx264", "-pix_fmt", "yuv420p", "-b:v", "600k"])
            .arg(&salida)
            .status()
            .unwrap();
        assert!(ok.success());
        e.subir_parte_tipo(&rec, &token, n, &std::fs::read(&salida).unwrap(), "video/mp4")
            .await;
    }
    e.pedir("POST", &format!("/v1/recordings/{rec}/finish"), Some(&token), None)
        .await;
    let estado = qawana_onvue::union::procesar_ya(&e.state, uuid::Uuid::parse_str(&rec).unwrap()).await;
    assert_eq!(estado.as_deref(), Some("lista"));
    let final_mp4 = e
        .bucket
        .ruta("escritorio/sitios/site_1/cursos/7/cuestionarios/31/sesiones/exs_ffp/final.mp4");
    let out = std::process::Command::new("ffprobe")
        .args(["-v", "error", "-show_entries", "stream=codec_type,width,height"])
        .args(["-of", "csv=p=0"])
        .arg(&final_mp4)
        .output()
        .unwrap();
    let _ = std::fs::remove_dir_all(&tmp);
    assert_eq!(String::from_utf8_lossy(&out.stdout).trim(), "video,1440,900");
}

#[test]
fn alto_del_video_final() {
    use qawana_onvue::union::{alto_maximo, args_union};
    // Teléfono y Laboratorio (cámara): 480p. Pantalla del examen (computador sin audio): 900p.
    assert_eq!(alto_maximo(false, false), 480);
    assert_eq!(alto_maximo(true, true), 480);
    assert_eq!(alto_maximo(true, false), 900);
    assert!(args_union(false, 900).iter().any(|a| a.contains("min(900,")));
}

/// Hace como si el último video hubiera llegado hace `segs` segundos.
async fn envejecer(db: &PgPool, rec: &str, segs: i32) {
    sqlx::query(
        "UPDATE grabaciones SET ultima_actividad = now() - make_interval(secs => $2),
                cierre_pedido_en = cierre_pedido_en - make_interval(secs => $2) WHERE id = $1::uuid",
    )
    .bind(rec)
    .bind(segs as f64)
    .execute(db)
    .await
    .unwrap();
}

/// Lo que hace el bucle del servicio: toma la siguiente y la une. `None`: no hay nada por unir.
async fn turno(e: &Entorno) -> Option<String> {
    let g = qawana_onvue::union::siguiente(&e.state).await.unwrap()?;
    let id = g.id;
    qawana_onvue::union::procesar(&e.state, g).await;
    Some(estado_de(&e.state.0.db, &id.to_string()).await)
}

async fn estado_de(db: &PgPool, rec: &str) -> String {
    sqlx::query_scalar("SELECT estado FROM grabaciones WHERE id = $1::uuid")
        .bind(rec)
        .fetch_one(db)
        .await
        .unwrap()
}

impl Entorno {
    /// La app empieza a grabar el examen (cámara o pantalla): (recording_id, token, next_part).
    async fn grabar_examen(&self, sesion: &str, attempt_id: i64, audio: bool) -> (String, String, i64) {
        let cuerpo = json!({"course_id": 7, "cmid": 31, "attempt_id": attempt_id, "audio": audio});
        let (st, r) = self.pedir("POST", "/v1/recordings", Some(sesion), Some(cuerpo)).await;
        assert_eq!(st, StatusCode::CREATED, "{r}");
        (
            r["recording_id"].as_str().unwrap().into(),
            r["recording_token"].as_str().unwrap().into(),
            r["next_part"].as_i64().unwrap(),
        )
    }
    async fn pagina(&self, attempt_id: i64, source: Fuente) -> String {
        let t = self.acceso_de(Accion::View, attempt_id, "https://onvue.qawana.app", source);
        self.pedir_crudo("GET", &format!("/ver?t={t}"), None, None).await.2
    }
}

/// Casen, 2026-12-23: el intento terminó y las tres grabaciones (cámara lateral, cámara y
/// pantalla) seguían «en curso» porque la app no avisó el cierre.
#[sqlx::test(migrator = "qawana_onvue::MIGRATOR")]
async fn las_tres_grabaciones_se_cierran_solas_sin_aviso_de_la_app(db: PgPool) {
    let e = entorno(db.clone());
    let (lateral, tl, _) = e.emparejar("exs_t1", 3001).await;
    let (camara, tc, _) = e.grabar_examen(&e.sesion("exs_t2", ""), 3002, true).await;
    let (pantalla, tp, _) = e.grabar_examen(&e.sesion("exs_t3", ""), 3003, false).await;
    for (rec, tok) in [(&lateral, &tl), (&camara, &tc), (&pantalla, &tp)] {
        e.subir_parte(rec, tok, 1, b"uno").await;
        e.subir_parte(rec, tok, 2, b"dos").await;
    }
    let casos = [
        (&lateral, 3001, Fuente::Phone),
        (&camara, 3002, Fuente::Desktop),
        (&pantalla, 3003, Fuente::Desktop),
    ];
    // Durante el examen no se toca.
    assert_eq!(turno(&e).await, None);
    for (rec, intento, fuente) in casos {
        assert!(e.pagina(intento, fuente).await.contains("está en curso"));
        envejecer(&db, rec, 301).await;
        assert!(e.pagina(intento, fuente).await.contains("se está procesando"));
    }
    for _ in 0..3 {
        assert_eq!(turno(&e).await.as_deref(), Some("lista"));
    }
    assert_eq!(turno(&e).await, None);
    for (rec, intento, fuente) in casos {
        assert_eq!(estado_de(&db, rec).await, "lista");
        assert!(e.pagina(intento, fuente).await.contains("<video controls"));
    }
}

/// Corte largo de internet: se cerró sola, después llegó el resto y el video queda completo.
#[sqlx::test(migrator = "qawana_onvue::MIGRATOR")]
async fn si_llega_mas_video_se_reabre_y_queda_completo(db: PgPool) {
    let e = entorno(db.clone());
    let (rec, token, _) = e.grabar_examen(&e.sesion("exs_r1", ""), 3100, true).await;
    e.subir_parte(&rec, &token, 1, b"uno").await;
    envejecer(&db, &rec, 301).await;
    assert_eq!(turno(&e).await.as_deref(), Some("lista"));

    e.subir_parte(&rec, &token, 2, b"dos").await;
    assert_eq!(estado_de(&db, &rec).await, "grabando");
    let (st, f) = e
        .pedir("POST", &format!("/v1/recordings/{rec}/finish"), Some(&token), None)
        .await;
    assert_eq!((st, f["status"].as_str()), (StatusCode::OK, Some("cerrando")));
    envejecer(&db, &rec, 130).await;
    assert_eq!(turno(&e).await.as_deref(), Some("lista"));
    let carpeta = "escritorio/sitios/site_1/cursos/7/cuestionarios/31/sesiones/exs_r1";
    let mp4 = std::fs::read(e.bucket.ruta(&format!("{carpeta}/final.mp4"))).unwrap();
    assert_eq!(mp4, b"unodos");
    // Cerrada por la app: las partes ya no hacen falta y no se reabre.
    assert!(!e.bucket.ruta(&format!("{carpeta}/partes/000001.webm")).exists());
    let (st, _) = e
        .pedir(
            "POST",
            &format!("/v1/recordings/{rec}/parts"),
            Some(&token),
            Some(json!({"n": 3, "content_type": "video/mp4", "bytes": 5})),
        )
        .await;
    assert_eq!(st, StatusCode::CONFLICT);
}

/// Llega video mientras se está uniendo: ese resultado incompleto no se anota.
#[sqlx::test(migrator = "qawana_onvue::MIGRATOR")]
async fn video_que_llega_durante_la_union(db: PgPool) {
    let e = entorno(db.clone());
    let (rec, token, _) = e.grabar_examen(&e.sesion("exs_r2", ""), 3101, true).await;
    e.subir_parte(&rec, &token, 1, b"uno").await;
    envejecer(&db, &rec, 301).await;
    let g = qawana_onvue::union::siguiente(&e.state).await.unwrap().unwrap();
    e.subir_parte(&rec, &token, 2, b"dos").await;
    qawana_onvue::union::procesar(&e.state, g).await;
    assert_eq!(estado_de(&db, &rec).await, "grabando");
    envejecer(&db, &rec, 301).await;
    assert_eq!(turno(&e).await.as_deref(), Some("lista"));
    // Al vencer el token se borran las partes guardadas por si llegaba más.
    let parte = "escritorio/sitios/site_1/cursos/7/cuestionarios/31/sesiones/exs_r2/partes/000001.webm";
    assert!(e.bucket.ruta(parte).exists());
    sqlx::query("UPDATE grabaciones SET token_grabacion_exp = now() - interval '1 minute'")
        .execute(&db)
        .await
        .unwrap();
    qawana_onvue::union::limpiar_reemplazadas(&e.state).await;
    assert!(!e.bucket.ruta(parte).exists());
    assert_eq!(turno(&e).await, None);
}

/// El estudiante cierra la app y vuelve a abrir el examen: sesión nueva, mismo intento. Antes la
/// segunda no podía grabar («attempt_taken») y la primera quedaba abierta.
#[sqlx::test(migrator = "qawana_onvue::MIGRATOR")]
async fn reabrir_el_examen_une_todo_en_un_video(db: PgPool) {
    let e = entorno(db.clone());
    // Computador; la primera sesión alcanzó a cerrarse sola.
    let (a, ta, _) = e.grabar_examen(&e.sesion("exs_c1", ""), 3200, true).await;
    e.subir_parte(&a, &ta, 1, b"uno").await;
    envejecer(&db, &a, 301).await;
    assert_eq!(turno(&e).await.as_deref(), Some("lista"));
    let (b, tb, sig) = e.grabar_examen(&e.sesion("exs_c2", ""), 3200, true).await;
    assert_eq!(sig, 1);
    e.subir_parte(&b, &tb, 1, b"dos").await;
    let (c, tc, _) = e.grabar_examen(&e.sesion("exs_c3", ""), 3200, true).await;
    e.subir_parte(&c, &tc, 1, b"tres").await;
    // Lo que le quedó pendiente a la sesión anterior todavía entra, en su lugar.
    e.subir_parte(&b, &tb, 2, b"dos-b").await;
    assert_eq!(estado_de(&db, &b).await, "continuada");
    e.pedir("POST", &format!("/v1/recordings/{c}/finish"), Some(&tc), None)
        .await;
    envejecer(&db, &c, 130).await;
    assert_eq!(turno(&e).await.as_deref(), Some("lista"));
    let base = "escritorio/sitios/site_1/cursos/7/cuestionarios/31/sesiones";
    let mp4 = std::fs::read(e.bucket.ruta(&format!("{base}/exs_c3/final.mp4"))).unwrap();
    assert_eq!(mp4, b"unodosdos-btres");
    // El video parcial de la primera sesión se borra.
    assert!(e.bucket.ruta(&format!("{base}/exs_c1/final.mp4")).exists());
    qawana_onvue::union::limpiar_reemplazadas(&e.state).await;
    assert!(!e.bucket.ruta(&format!("{base}/exs_c1/final.mp4")).exists());
    assert!(e.pagina(3200, Fuente::Desktop).await.contains("exs_c3/final.mp4"));

    // Teléfono: el intento llega después de emparejar; al anterior se le pide parar.
    let (t1, k1, _) = e.emparejar("exs_p1", 3300).await;
    e.subir_parte(&t1, &k1, 1, b"A").await;
    let (t2, k2, s2) = e.emparejar("exs_p2", 3300).await;
    let (st, u) = e
        .pedir(
            "POST",
            &format!("/v1/recordings/{t1}/parts"),
            Some(&k1),
            Some(json!({"n": 2, "content_type": "video/webm", "bytes": 5})),
        )
        .await;
    assert_eq!((st, u["recording_status"].as_str()), (StatusCode::OK, Some("cerrando")));
    e.subir_parte(&t2, &k2, 1, b"B").await;
    e.pedir("POST", &format!("/v1/recordings/{t2}/finish"), Some(&s2), None)
        .await;
    envejecer(&db, &t2, 130).await;
    assert_eq!(turno(&e).await.as_deref(), Some("lista"));
    let base = "sitios/site_1/cursos/7/cuestionarios/31/sesiones";
    let mp4 = std::fs::read(e.bucket.ruta(&format!("{base}/exs_p2/final.mp4"))).unwrap();
    assert_eq!(mp4, b"AB");
    assert!(
        e.bucket.ruta(&format!("{base}/exs_p1/partes/000001.webm")).exists(),
        "evidencia original"
    );
}

/// El mismo intento de otro estudiante no se puede tomar.
#[sqlx::test(migrator = "qawana_onvue::MIGRATOR")]
async fn un_intento_ajeno_no_se_toma(db: PgPool) {
    let e = entorno(db.clone());
    let (a, _, _) = e.grabar_examen(&e.sesion("exs_x1", ""), 3400, true).await;
    sqlx::query("UPDATE grabaciones SET moodle_user_id = 99 WHERE id = $1::uuid")
        .bind(&a)
        .execute(&db)
        .await
        .unwrap();
    let (st, err) = e
        .pedir(
            "POST",
            "/v1/recordings",
            Some(&e.sesion("exs_x2", "")),
            Some(json!({"course_id": 7, "cmid": 31, "attempt_id": 3400})),
        )
        .await;
    assert_eq!(
        (st, err["title"].as_str()),
        (StatusCode::CONFLICT, Some("attempt_taken"))
    );
    assert_eq!(estado_de(&db, &a).await, "grabando");
}
