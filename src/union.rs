//! Trabajo en segundo plano: une las partes en un MP4 H.264 con ffmpeg,
//! genera una miniatura por minuto y guarda `manifiesto.json`.
//!
//! Cada parte que sube el teléfono es un archivo de video completo (el
//! teléfono reinicia MediaRecorder cada 10 s), así ffmpeg puede unirlas con
//! el demuxer `concat` aunque falten partes en medio.

use std::path::{Path, PathBuf};
use std::time::Duration;

use sha2::{Digest, Sha256};
use tokio::io::AsyncReadExt;
use uuid::Uuid;

use crate::grabacion::{self, FinalManifiesto, Grabacion, Manifiesto, Parte, ParteManifiesto, COLUMNAS};
use crate::{unix_now, AppState};

/// Bucle del trabajo. Al arrancar devuelve a la cola lo que quedó a medias.
pub async fn bucle(s: AppState) {
    if let Err(e) = sqlx::query("UPDATE grabaciones SET estado = 'cerrando' WHERE estado = 'procesando'")
        .execute(&s.0.db)
        .await
    {
        tracing::error!("no se pudo reencolar: {e}");
    }
    loop {
        match siguiente(&s).await {
            Ok(Some(g)) => procesar(&s, g).await,
            Ok(None) => {
                limpiar(&s).await;
                tokio::time::sleep(Duration::from_secs(10)).await;
            }
            Err(e) => {
                tracing::error!("cola de unión: {e}");
                tokio::time::sleep(Duration::from_secs(30)).await;
            }
        }
    }
}

/// Toma la siguiente grabación lista para unir: cerrada hace más de la espera,
/// o abandonada (el token del teléfono venció sin cierre).
pub async fn siguiente(s: &AppState) -> Result<Option<Grabacion>, sqlx::Error> {
    sqlx::query_as::<_, Grabacion>(&format!(
        "UPDATE grabaciones SET estado = 'procesando', intentos_union = intentos_union + 1,
                cierre_pedido_en = COALESCE(cierre_pedido_en, now())
         WHERE id = (
            SELECT id FROM grabaciones
            WHERE (estado = 'cerrando' AND cierre_pedido_en < now() - make_interval(secs => $1))
               OR (estado = 'grabando' AND token_grabacion_exp < now())
            ORDER BY cierre_pedido_en NULLS LAST
            LIMIT 1 FOR UPDATE SKIP LOCKED)
         RETURNING {COLUMNAS}"
    ))
    .bind(s.0.cfg.finish_grace_secs as f64)
    .fetch_optional(&s.0.db)
    .await
}

async fn limpiar(s: &AppState) {
    let _ = sqlx::query("DELETE FROM jti_usados WHERE vence_en < now() - interval '1 day'")
        .execute(&s.0.db)
        .await;
    vencer(s).await;
}

/// Grabaciones que pasaron su retención (perfil Laboratorio: 30 días): se borra el video, las
/// miniaturas y el manifiesto del bucket y quedan `vencida`. La regla de ciclo de vida del
/// bucket hace lo mismo por su cuenta (respaldo por si este servicio estuvo apagado).
pub async fn vencer(s: &AppState) -> usize {
    let vencidas: Vec<Grabacion> = match sqlx::query_as::<_, Grabacion>(&format!(
        "SELECT {COLUMNAS} FROM grabaciones WHERE estado = 'lista' AND vence_en <= now() ORDER BY vence_en LIMIT 50"
    ))
    .fetch_all(&s.0.db)
    .await
    {
        Ok(v) => v,
        Err(e) => {
            tracing::error!("buscar grabaciones vencidas: {e}");
            return 0;
        }
    };
    let mut n = 0;
    for g in vencidas {
        let mut objetos = vec![g.objeto_final(), g.objeto_manifiesto()];
        objetos.extend((1..=g.miniaturas.unwrap_or(0).max(0) as usize).map(|i| g.objeto_miniatura(i)));
        let mut error = None;
        for o in &objetos {
            if let Err(e) = s.0.almacen.borrar(o).await {
                error = Some(e);
                break;
            }
        }
        if let Some(e) = error {
            tracing::warn!(grabacion = %g.id, "no se pudo borrar al vencer: {e}");
            continue;
        }
        if sqlx::query("UPDATE grabaciones SET estado = 'vencida' WHERE id = $1 AND estado = 'lista'")
            .bind(g.id)
            .execute(&s.0.db)
            .await
            .is_ok()
        {
            n += 1;
        }
    }
    n
}

/// Une una grabación y deja el resultado en la base. Los errores se reintentan
/// hasta `max_merge_attempts`; después la grabación queda `fallida`.
pub async fn procesar(s: &AppState, g: Grabacion) {
    let dir = PathBuf::from(&s.0.cfg.work_dir).join(g.id.to_string());
    let r = unir(s, &g, &dir).await;
    let _ = tokio::fs::remove_dir_all(&dir).await;
    let db = &s.0.db;
    let res = match r {
        Ok(Resultado::SinPartes) => {
            sqlx::query("UPDATE grabaciones SET estado = 'sin_grabacion', procesada_en = now() WHERE id = $1")
                .bind(g.id)
                .execute(db)
                .await
        }
        Ok(Resultado::Lista(m)) => {
            sqlx::query(
                "UPDATE grabaciones SET estado = 'lista', procesada_en = now(), error_union = NULL,
                        final_sha256 = $2, final_bytes = $3, duracion_seg = $4, miniaturas = $5, huecos = $6,
                        vence_en = CASE WHEN retencion_dias IS NULL THEN NULL
                                        ELSE now() + make_interval(days => retencion_dias) END
                 WHERE id = $1",
            )
            .bind(g.id)
            .bind(&m.final_.sha256)
            .bind(m.final_.bytes)
            .bind(m.final_.duracion_seg)
            .bind(m.miniaturas.len() as i32)
            .bind(sqlx::types::Json(&m.huecos))
            .execute(db)
            .await
        }
        Err(e) => {
            tracing::warn!(grabacion = %g.id, "unión fallida (intento {}): {e}", g.intentos_union);
            let fallida = g.intentos_union >= s.0.cfg.max_merge_attempts;
            sqlx::query(
                "UPDATE grabaciones SET estado = CASE WHEN $3 THEN 'fallida' ELSE 'cerrando' END,
                        cierre_pedido_en = now(), error_union = $2 WHERE id = $1",
            )
            .bind(g.id)
            .bind(e.chars().take(2000).collect::<String>())
            .bind(fallida)
            .execute(db)
            .await
        }
    };
    if let Err(e) = res {
        tracing::error!(grabacion = %g.id, "no se pudo guardar el resultado de la unión: {e}");
    }
}

pub enum Resultado {
    SinPartes,
    Lista(Box<Manifiesto>),
}

async fn unir(s: &AppState, g: &Grabacion, dir: &Path) -> Result<Resultado, String> {
    let partes: Vec<Parte> = sqlx::query_as(
        "SELECT numero, objeto, tipo, pedida_en, subida_en, sha256, bytes FROM partes
         WHERE grabacion_id = $1 AND subida_en IS NOT NULL ORDER BY numero",
    )
    .bind(g.id)
    .fetch_all(&s.0.db)
    .await
    .map_err(|e| e.to_string())?;
    if partes.is_empty() {
        return Ok(Resultado::SinPartes);
    }
    let _ = tokio::fs::remove_dir_all(dir).await;
    tokio::fs::create_dir_all(dir.join("miniaturas"))
        .await
        .map_err(|e| format!("crear {dir:?}: {e}"))?;

    // 1. Bajar las partes y comprobar su hash.
    let almacen = &s.0.almacen;
    let mut lista = String::new();
    for p in &partes {
        let nombre = p.objeto.rsplit('/').next().unwrap_or("parte");
        let destino = dir.join(nombre);
        almacen.descargar(&p.objeto, &destino).await?;
        let sha = sha256_archivo(&destino).await?;
        if p.sha256.as_deref() != Some(sha.as_str()) {
            return Err(format!("la parte {} no coincide con su sha256", p.numero));
        }
        lista.push_str(&format!("file '{nombre}'\n"));
    }
    tokio::fs::write(dir.join("lista.txt"), lista)
        .await
        .map_err(|e| e.to_string())?;

    // 2. Unir en H.264 con faststart para ver por rangos. El teléfono no graba audio; el
    //    computador sí (AAC), salvo con el perfil «Solo Monitor», que graba la pantalla.
    let ffmpeg = &s.0.cfg.ffmpeg;
    correr(ffmpeg, dir, &args_union(g.con_audio, alto_maximo(g.es_escritorio(), g.con_audio))).await?;
    // 3. Una miniatura por minuto.
    correr(ffmpeg, dir, &args_miniaturas()).await?;

    let final_path = dir.join("final.mp4");
    let sha_final = sha256_archivo(&final_path).await?;
    let bytes_final = tokio::fs::metadata(&final_path).await.map_err(|e| e.to_string())?.len() as i64;
    let duracion = duracion(ffmpeg, dir).await.unwrap_or(0.0);

    let mut miniaturas: Vec<PathBuf> = Vec::new();
    let mut rd = tokio::fs::read_dir(dir.join("miniaturas"))
        .await
        .map_err(|e| e.to_string())?;
    while let Some(e) = rd.next_entry().await.map_err(|e| e.to_string())? {
        miniaturas.push(e.path());
    }
    miniaturas.sort();

    // 4. Subir resultado: MP4, miniaturas y manifiesto.
    almacen.subir(&final_path, &g.objeto_final(), "video/mp4").await?;
    let mut objetos_min = Vec::new();
    for (i, m) in miniaturas.iter().enumerate() {
        let objeto = g.objeto_miniatura(i + 1);
        almacen.subir(m, &objeto, "image/jpeg").await?;
        objetos_min.push(objeto);
    }
    let m = manifiesto(s, g, &partes, sha_final, bytes_final, duracion, objetos_min);
    let ruta = dir.join("manifiesto.json");
    tokio::fs::write(&ruta, serde_json::to_vec_pretty(&m).map_err(|e| e.to_string())?)
        .await
        .map_err(|e| e.to_string())?;
    almacen.subir(&ruta, &g.objeto_manifiesto(), "application/json").await?;
    // 5. Las partes del computador se borran: el MP4 ya está verificado contra sus hashes, que
    //    quedan en el manifiesto, y así no se paga dos veces el almacenamiento. Las del
    //    teléfono se guardan como el original de la evidencia.
    if g.es_escritorio() {
        for p in &partes {
            if let Err(e) = almacen.borrar(&p.objeto).await {
                tracing::warn!(grabacion = %g.id, "no se pudo borrar la parte {}: {e}", p.numero);
            }
        }
    }
    Ok(Resultado::Lista(Box::new(m)))
}

/// Alto máximo del video final: 480p para las cámaras y 900p para la pantalla del examen
/// (computador sin audio), porque ahí hay que poder leer las preguntas.
pub fn alto_maximo(escritorio: bool, con_audio: bool) -> u32 {
    if escritorio && !con_audio {
        900
    } else {
        480
    }
}

pub fn args_union(con_audio: bool, alto: u32) -> Vec<String> {
    let audio: &[&'static str] = if con_audio {
        &["-c:a", "aac", "-b:a", "48k", "-ac", "1"]
    } else {
        &["-an"]
    };
    let mut v = vec![
        "-hide_banner",
        "-nostdin",
        "-y",
        "-fflags",
        "+genpts",
        "-f",
        "concat",
        "-safe",
        "0",
        "-i",
        "lista.txt",
    ];
    v.extend_from_slice(audio);
    let escala = format!("scale=-2:'min({alto},trunc(ih/2)*2)'");
    v.extend_from_slice(&[
        "-vf",
        &escala,
        "-c:v",
        "libx264",
        "-preset",
        "veryfast",
        "-crf",
        "28",
        "-pix_fmt",
        "yuv420p",
        "-movflags",
        "+faststart",
        "final.mp4",
    ]);
    v.into_iter().map(String::from).collect()
}

pub fn args_miniaturas() -> Vec<&'static str> {
    vec![
        "-hide_banner",
        "-nostdin",
        "-y",
        "-i",
        "final.mp4",
        "-vf",
        "fps=1/60,scale=320:-2",
        "-q:v",
        "5",
        "miniaturas/%04d.jpg",
    ]
}

fn manifiesto(
    s: &AppState,
    g: &Grabacion,
    partes: &[Parte],
    sha: String,
    bytes: i64,
    duracion: f64,
    miniaturas: Vec<String>,
) -> Manifiesto {
    let tiempos: Vec<(i32, i64)> = partes
        .iter()
        .map(|p| (p.numero, p.pedida_en.unix_timestamp()))
        .collect();
    Manifiesto {
        version: 1,
        grabacion_id: g.id,
        fuente: g.fuente.clone(),
        con_audio: g.con_audio,
        session_id: g.session_id.clone(),
        institution_id: g.institution_id.clone(),
        site_id: g.site_id.clone(),
        course_id: g.course_id,
        quiz_id: g.quiz_id,
        cmid: g.cmid,
        attempt_id: g.attempt_id,
        moodle_user_id: g.moodle_user_id,
        segundos_parte: s.0.cfg.part_seconds,
        huecos: grabacion::huecos(&tiempos, s.0.cfg.part_seconds),
        partes: partes
            .iter()
            .map(|p| ParteManifiesto {
                n: p.numero,
                objeto: p.objeto.clone(),
                sha256: p.sha256.clone().unwrap_or_default(),
                bytes: p.bytes.unwrap_or(0),
                pedida_en: p.pedida_en.unix_timestamp(),
                subida_en: p.subida_en.map_or(0, |t| t.unix_timestamp()),
            })
            .collect(),
        final_: FinalManifiesto {
            objeto: g.objeto_final(),
            sha256: sha,
            bytes,
            duracion_seg: duracion,
            codec: "h264",
        },
        miniaturas,
        generado_en: unix_now(),
    }
}

async fn correr<A: AsRef<std::ffi::OsStr>>(bin: &str, dir: &Path, args: &[A]) -> Result<(), String> {
    let out = tokio::process::Command::new(bin)
        .args(args)
        .current_dir(dir)
        .kill_on_drop(true)
        .output()
        .await
        .map_err(|e| format!("no se pudo ejecutar {bin}: {e}"))?;
    if out.status.success() {
        Ok(())
    } else {
        let err = String::from_utf8_lossy(&out.stderr);
        let cola: String = err.chars().rev().take(1500).collect::<String>().chars().rev().collect();
        Err(format!("{bin} terminó con {}: {cola}", out.status))
    }
}

/// Duración con ffprobe (junto a ffmpeg).
async fn duracion(ffmpeg: &str, dir: &Path) -> Option<f64> {
    let ffprobe = ffmpeg
        .strip_suffix("ffmpeg")
        .map_or_else(|| "ffprobe".to_string(), |dir| format!("{dir}ffprobe"));
    let out = tokio::process::Command::new(ffprobe)
        .args([
            "-v",
            "error",
            "-show_entries",
            "format=duration",
            "-of",
            "default=nw=1:nk=1",
            "final.mp4",
        ])
        .current_dir(dir)
        .output()
        .await
        .ok()?;
    String::from_utf8_lossy(&out.stdout).trim().parse().ok()
}

pub async fn sha256_archivo(p: &Path) -> Result<String, String> {
    let mut f = tokio::fs::File::open(p)
        .await
        .map_err(|e| format!("abrir {p:?}: {e}"))?;
    let mut h = Sha256::new();
    let mut buf = vec![0u8; 256 * 1024];
    loop {
        let n = f.read(&mut buf).await.map_err(|e| format!("leer {p:?}: {e}"))?;
        if n == 0 {
            break;
        }
        h.update(&buf[..n]);
    }
    Ok(hex::encode(h.finalize()))
}

/// Usado por las pruebas para forzar la unión sin esperar.
pub async fn procesar_ya(s: &AppState, id: Uuid) -> Option<String> {
    let g = sqlx::query_as::<_, Grabacion>(&format!(
        "UPDATE grabaciones SET estado = 'procesando', intentos_union = intentos_union + 1 WHERE id = $1 RETURNING {COLUMNAS}"
    ))
    .bind(id)
    .fetch_optional(&s.0.db)
    .await
    .ok()??;
    procesar(s, g).await;
    sqlx::query_scalar("SELECT estado FROM grabaciones WHERE id = $1")
        .bind(id)
        .fetch_one(&s.0.db)
        .await
        .ok()
}
