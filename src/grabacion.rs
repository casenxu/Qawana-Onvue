//! Modelo de una grabación: filas, rutas en el bucket, huecos y manifiesto.

use serde::Serialize;
use time::OffsetDateTime;
use uuid::Uuid;

#[derive(Debug, Clone, sqlx::FromRow)]
pub struct Grabacion {
    pub id: Uuid,
    pub session_id: String,
    pub institution_id: String,
    pub site_id: String,
    pub moodle_user_id: i64,
    pub course_id: i64,
    pub quiz_id: i64,
    pub cmid: i64,
    /// Se conoce cuando la app crea el intento (después del emparejamiento).
    pub attempt_id: Option<i64>,
    pub estado: String,
    pub token_grabacion_exp: Option<OffsetDateTime>,
    pub creada_en: OffsetDateTime,
    pub cierre_pedido_en: Option<OffsetDateTime>,
    pub procesada_en: Option<OffsetDateTime>,
    pub intentos_union: i32,
    pub error_union: Option<String>,
    pub final_sha256: Option<String>,
    pub final_bytes: Option<i64>,
    pub duracion_seg: Option<f64>,
    pub miniaturas: Option<i32>,
    pub huecos: sqlx::types::Json<Vec<Hueco>>,
    /// `telefono` (segunda cámara) o `escritorio` (la app graba el examen: perfil Laboratorio).
    pub fuente: String,
    pub con_audio: bool,
    /// Días que se guarda el video después de unirlo (`None`: sin vencimiento propio).
    pub retencion_dias: Option<i32>,
    /// Cuándo se borra el video (se fija al unirlo).
    pub vence_en: Option<OffsetDateTime>,
    /// Última señal de quien graba (token, foto del encuadre o parte).
    pub ultima_actividad: OffsetDateTime,
    /// La cerró el servicio por falta de video: si llega más, se reabre.
    pub cierre_automatico: bool,
    /// El intento siguió en otra sesión: sus partes se unen en esa grabación.
    pub continua_en: Option<Uuid>,
}

pub const COLUMNAS: &str = "id, session_id, institution_id, site_id, moodle_user_id, course_id, quiz_id, cmid, \
     attempt_id, estado, token_grabacion_exp, creada_en, cierre_pedido_en, procesada_en, intentos_union, \
     error_union, final_sha256, final_bytes, duracion_seg, miniaturas, huecos, fuente, con_audio, \
     retencion_dias, vence_en, ultima_actividad, cierre_automatico, continua_en";

pub const FUENTE_TELEFONO: &str = "telefono";
pub const FUENTE_ESCRITORIO: &str = "escritorio";

/// Carpeta raíz de las grabaciones del computador. La regla de ciclo de vida del bucket borra
/// todo lo que está debajo a los 30 días (`deploy/ciclo-de-vida.json`), además del borrado que
/// hace el propio servicio al vencer (`union::vencer`).
pub const PREFIJO_ESCRITORIO: &str = "escritorio";

#[derive(Debug, Clone, sqlx::FromRow)]
pub struct Parte {
    /// La grabación donde se subió: la misma o una anterior del mismo intento.
    pub grabacion_id: Uuid,
    pub numero: i32,
    pub objeto: String,
    pub tipo: String,
    pub pedida_en: OffsetDateTime,
    pub subida_en: Option<OffsetDateTime>,
    pub sha256: Option<String>,
    pub bytes: Option<i64>,
}

/// Un identificador que va en una ruta del bucket: sólo `A-Za-z0-9_-`.
pub fn id_seguro(s: &str) -> bool {
    !s.is_empty() && s.len() <= 64 && s.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
}

impl Grabacion {
    /// `sitios/<sitio>/cursos/<curso>/cuestionarios/<cmid>/sesiones/<sesión>`. Va por sesión y no
    /// por intento porque el teléfono empieza a subir antes de que exista el intento.
    /// Las del computador van debajo de `escritorio/` (ver [`PREFIJO_ESCRITORIO`]).
    pub fn carpeta(&self) -> String {
        let base = format!(
            "sitios/{}/cursos/{}/cuestionarios/{}/sesiones/{}",
            self.site_id, self.course_id, self.cmid, self.session_id
        );
        if self.es_escritorio() {
            format!("{PREFIJO_ESCRITORIO}/{base}")
        } else {
            base
        }
    }
    pub fn es_escritorio(&self) -> bool {
        self.fuente == FUENTE_ESCRITORIO
    }
    /// ¿Ya pasó su retención (aunque la limpieza todavía no la marque `vencida`)?
    pub fn vencida(&self, now: i64) -> bool {
        self.estado == "vencida" || self.vence_en.is_some_and(|v| v.unix_timestamp() <= now)
    }
    /// ¿La cerró el servicio y todavía puede recibir más video?
    pub fn reabrible(&self) -> bool {
        self.cierre_automatico
            && matches!(
                self.estado.as_str(),
                "cerrando" | "procesando" | "lista" | "sin_grabacion"
            )
    }
    /// Figura `grabando` pero ya no llega video: está por cerrarse sola.
    pub fn inactiva(&self, idle_secs: i64, now: i64) -> bool {
        self.estado == "grabando" && now - self.ultima_actividad.unix_timestamp() >= idle_secs
    }
    pub fn objeto_parte(&self, n: i32, ext: &str) -> String {
        format!("{}/partes/{n:06}.{ext}", self.carpeta())
    }
    pub fn objeto_final(&self) -> String {
        format!("{}/final.mp4", self.carpeta())
    }
    pub fn objeto_manifiesto(&self) -> String {
        format!("{}/manifiesto.json", self.carpeta())
    }
    pub fn objeto_miniatura(&self, i: usize) -> String {
        format!("{}/miniaturas/{i:04}.jpg", self.carpeta())
    }
}

/// Tipo de video que acepta el servicio y su extensión.
/// `video/webm;codecs=vp8` se reduce a `video/webm`: es lo que se firma.
pub fn tipo_video(content_type: &str) -> Option<(&'static str, &'static str)> {
    match content_type.split(';').next()?.trim().to_ascii_lowercase().as_str() {
        "video/mp4" => Some(("video/mp4", "mp4")),
        "video/webm" => Some(("video/webm", "webm")),
        _ => None,
    }
}

/// Tramo sin video o con hora incierta, en horas del servidor (segundos Unix).
#[derive(Debug, Clone, PartialEq, Serialize, serde::Deserialize)]
pub struct Hueco {
    pub desde: i64,
    pub hasta: i64,
    /// `sin_video`: faltan partes. `hora_incierta`: hay video, pero las partes
    /// llegaron tarde (por ejemplo, se guardaron sin conexión y se subieron luego).
    pub tipo: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub partes: Vec<i32>,
}

/// Calcula los huecos a partir de las partes subidas `(numero, hora_servidor)`.
///
/// La hora de cada parte es cuando el teléfono pidió su URL (≈ fin de la parte).
/// * Números que faltan entre dos partes → `sin_video` desde la hora de la
///   anterior hasta el inicio estimado de la siguiente.
/// * Partes que faltan al principio → `sin_video` antes de la primera.
/// * Dos partes seguidas con más de 3 partes de diferencia en el reloj →
///   `hora_incierta`.
pub fn huecos(partes: &[(i32, i64)], segundos_parte: i64) -> Vec<Hueco> {
    let mut v: Vec<(i32, i64)> = partes.to_vec();
    v.sort_by_key(|p| p.0);
    let mut out = Vec::new();
    if let Some(&(primero, t)) = v.first() {
        if primero > 1 {
            let faltan = primero as i64 - 1;
            out.push(Hueco {
                desde: t - segundos_parte * (faltan + 1),
                hasta: t - segundos_parte,
                tipo: "sin_video".into(),
                partes: (1..primero).collect(),
            });
        }
    }
    for w in v.windows(2) {
        let ((a, ta), (b, tb)) = (w[0], w[1]);
        if b > a + 1 {
            out.push(Hueco {
                desde: ta,
                hasta: (tb - segundos_parte).max(ta),
                tipo: "sin_video".into(),
                partes: (a + 1..b).collect(),
            });
        } else if tb - ta > 3 * segundos_parte {
            out.push(Hueco {
                desde: ta,
                hasta: tb - segundos_parte,
                tipo: "hora_incierta".into(),
                partes: vec![],
            });
        }
    }
    out
}

/// Huecos de un video hecho con varias grabaciones del mismo intento (la app se cerró y se volvió
/// a abrir): los de cada tramo, numerados aparte, y el tiempo sin video entre tramo y tramo.
pub fn huecos_por_tramos(tramos: &[Vec<(i32, i64)>], segundos_parte: i64) -> Vec<Hueco> {
    let mut out = Vec::new();
    let mut fin_anterior: Option<i64> = None;
    for t in tramos.iter().filter(|t| !t.is_empty()) {
        let inicio = t.iter().map(|p| p.1).min().unwrap_or(0) - segundos_parte;
        if let Some(fin) = fin_anterior.filter(|fin| inicio - fin > segundos_parte) {
            out.push(Hueco {
                desde: fin,
                hasta: inicio,
                tipo: "sin_video".into(),
                partes: vec![],
            });
        }
        out.extend(huecos(t, segundos_parte));
        fin_anterior = t.iter().map(|p| p.1).max();
    }
    out
}

#[derive(Debug, Serialize)]
pub struct ParteManifiesto {
    pub n: i32,
    pub objeto: String,
    pub sha256: String,
    pub bytes: i64,
    pub pedida_en: i64,
    pub subida_en: i64,
}

#[derive(Debug, Serialize)]
pub struct FinalManifiesto {
    pub objeto: String,
    pub sha256: String,
    pub bytes: i64,
    pub duracion_seg: f64,
    pub codec: &'static str,
}

/// `manifiesto.json`: lo que se guarda junto al video para la cadena de custodia.
#[derive(Debug, Serialize)]
pub struct Manifiesto {
    pub version: u32,
    pub grabacion_id: Uuid,
    /// `telefono` o `escritorio`.
    pub fuente: String,
    pub con_audio: bool,
    pub session_id: String,
    pub institution_id: String,
    pub site_id: String,
    pub course_id: i64,
    pub quiz_id: i64,
    pub cmid: i64,
    pub attempt_id: Option<i64>,
    pub moodle_user_id: i64,
    pub segundos_parte: i64,
    pub partes: Vec<ParteManifiesto>,
    pub huecos: Vec<Hueco>,
    #[serde(rename = "final")]
    pub final_: FinalManifiesto,
    pub miniaturas: Vec<String>,
    /// Hora del servidor al generar el manifiesto.
    pub generado_en: i64,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rutas_en_el_bucket() {
        let g = ejemplo();
        assert_eq!(g.carpeta(), "sitios/site_1/cursos/7/cuestionarios/31/sesiones/exs_1");
        assert_eq!(
            g.objeto_parte(12, "webm"),
            "sitios/site_1/cursos/7/cuestionarios/31/sesiones/exs_1/partes/000012.webm"
        );
        assert_eq!(
            g.objeto_miniatura(3),
            "sitios/site_1/cursos/7/cuestionarios/31/sesiones/exs_1/miniaturas/0003.jpg"
        );
    }

    #[test]
    fn el_computador_va_debajo_de_escritorio() {
        let mut g = ejemplo();
        g.fuente = FUENTE_ESCRITORIO.into();
        assert_eq!(
            g.objeto_final(),
            "escritorio/sitios/site_1/cursos/7/cuestionarios/31/sesiones/exs_1/final.mp4"
        );
        assert!(!g.vencida(0));
        g.vence_en = Some(OffsetDateTime::UNIX_EPOCH + time::Duration::days(30));
        assert!(!g.vencida(86_400));
        assert!(g.vencida(31 * 86_400));
    }

    #[test]
    fn ids_seguros() {
        assert!(id_seguro("site_AB-12"));
        assert!(!id_seguro("../x"));
        assert!(!id_seguro("a/b"));
        assert!(!id_seguro(""));
    }

    #[test]
    fn tipos_de_video() {
        assert_eq!(tipo_video("video/webm;codecs=vp8"), Some(("video/webm", "webm")));
        assert_eq!(tipo_video("VIDEO/MP4"), Some(("video/mp4", "mp4")));
        assert_eq!(tipo_video("image/png"), None);
    }

    #[test]
    fn sin_huecos() {
        assert!(huecos(&[(1, 10), (2, 20), (3, 30)], 10).is_empty());
    }

    #[test]
    fn huecos_por_partes_que_faltan() {
        let h = huecos(&[(3, 1030), (4, 1040), (8, 1100), (9, 1110)], 10);
        assert_eq!(
            h,
            vec![
                Hueco {
                    desde: 1000,
                    hasta: 1020,
                    tipo: "sin_video".into(),
                    partes: vec![1, 2]
                },
                Hueco {
                    desde: 1040,
                    hasta: 1090,
                    tipo: "sin_video".into(),
                    partes: vec![5, 6, 7]
                },
            ]
        );
    }

    #[test]
    fn hora_incierta_si_llegan_tarde() {
        let h = huecos(&[(1, 10), (2, 200), (3, 201)], 10);
        assert_eq!(
            h,
            vec![Hueco {
                desde: 10,
                hasta: 190,
                tipo: "hora_incierta".into(),
                partes: vec![]
            }]
        );
    }

    #[test]
    fn huecos_entre_tramos_del_mismo_intento() {
        let h = huecos_por_tramos(&[vec![(1, 110), (2, 120)], vec![], vec![(1, 310), (2, 320)]], 10);
        assert_eq!(
            h,
            vec![Hueco {
                desde: 120,
                hasta: 300,
                tipo: "sin_video".into(),
                partes: vec![]
            }]
        );
    }

    fn ejemplo() -> Grabacion {
        Grabacion {
            id: Uuid::nil(),
            session_id: "exs_1".into(),
            institution_id: "inst_1".into(),
            site_id: "site_1".into(),
            moodle_user_id: 42,
            course_id: 7,
            quiz_id: 5,
            cmid: 31,
            attempt_id: Some(900),
            estado: "grabando".into(),
            token_grabacion_exp: None,
            creada_en: OffsetDateTime::UNIX_EPOCH,
            cierre_pedido_en: None,
            procesada_en: None,
            intentos_union: 0,
            error_union: None,
            final_sha256: None,
            final_bytes: None,
            duracion_seg: None,
            miniaturas: None,
            huecos: sqlx::types::Json(vec![]),
            fuente: FUENTE_TELEFONO.into(),
            con_audio: false,
            retencion_dias: None,
            vence_en: None,
            ultima_actividad: OffsetDateTime::UNIX_EPOCH,
            cierre_automatico: false,
            continua_en: None,
        }
    }
}
