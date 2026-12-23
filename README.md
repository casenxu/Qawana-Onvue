# Qawana · servicio de grabaciones (onvue)

Servicio independiente de la **segunda cámara** (etapa 1, sólo grabaciones):
el teléfono del estudiante graba el examen de lado y sube el video por partes
de 10 s **directo al bucket** con URL firmadas. Este servicio:

- empareja el teléfono con la sesión de examen de la app de escritorio;
- firma la subida de cada parte (URL V4 de Cloud Storage, 2 minutos);
- lleva el índice con hashes SHA-256 y horas **del servidor**;
- une las partes en un MP4 H.264 con ffmpeg, con una miniatura por minuto y
  `manifiesto.json` (hashes y huecos);
- abre el reproductor o la descarga con enlaces de Cloud CDN de 5 minutos,
  sólo con un token del SaaS de un solo uso, y deja auditoría de cada uso.

El video nunca pasa por este servidor. No guarda nombres: sólo ids de Moodle
y del SaaS. Diseño aprobado:
[Etapa 1: grabaciones de la segunda cámara](https://claude.ai/artifact/HPoab9skiAJ29UcUd5rc5d).

## Grabación del computador (perfil Laboratorio)

Desde el 2026-12-18 la app de escritorio también graba aquí todo el examen cuando el
cuestionario usa el perfil **Laboratorio** (o la grabación «Video completo en la nube»):

- `POST /v1/recordings` con el token de sesión crea (o retoma) la grabación `escritorio` de la
  sesión y entrega un token de grabación de 12 h; con él la app usa los mismos
  `…/parts`, `…/parts/{n}/done` y `…/finish` que el teléfono. Una sesión puede tener las dos.
- Cada parte es un MP4 (macOS) o WebM (Windows) completo de 10 s con audio; se unen en H.264
  480p + AAC. Con el perfil **Solo Monitor** (2026-12-22, computador sin cámara) la app graba la
  pantalla del examen y crea la grabación con `"audio": false`: se une sin audio y hasta 900p
  para que las preguntas se puedan leer.
- Todo va debajo de `escritorio/sitios/…`. Al unir se borran las partes (los hashes quedan en
  el manifiesto) y se fija `vence_en` = 30 días. El servicio borra el video al vencer
  (`estado = vencida`) y la regla del bucket `deploy/ciclo-de-vida.json` borra `escritorio/` a
  los 31 días como respaldo.
- Para ver o descargar, el token `recording_access` lleva `"source": "desktop"`.

## Piezas

| Pieza | Dónde |
|---|---|
| Servicio (Rust, axum, tokio, sqlx) | `onvue.qawana.app` → VM `onvue-qawana-app` (podman + systemd, detrás de nginx) |
| Base de datos | Cloud SQL `qawana-app`, base y usuario `onvue`, IP privada |
| Bucket | `gs://qawana-onvue-grabaciones` (us-east4, acceso uniforme, sin acceso público) |
| CDN | `video.qawana.app` → balanceador global con backend bucket y Cloud CDN, clave `onvue-key-1` |
| Cuenta de servicio | `onvue-app@exdu-qawana.iam.gserviceaccount.com`, sin archivo de clave |

## Confianza

| Quién | Credencial | Lo verifica |
|---|---|---|
| App de escritorio | token `qw1` `exam_session` del SaaS | firma Ed25519 con `ONVUE_SAAS_PUBLIC_KEYS` |
| Teléfono | QR de 32 bytes o código `XXXX-XXXX` (un solo uso, 15 min) → token de grabación (6 h), activo sólo después de que la app confirma el número de 4 dígitos | hash en la base |
| Moodle / panel (ver, descargar) | token `qw1` `recording_access` de 60 s y un solo uso, firmado por el SaaS | firma, `aud`, `action`, `jti` |

El endpoint que necesita el SaaS para el último caso está propuesto en
[`docs/token-acceso-saas.md`](docs/token-acceso-saas.md) (no implementado en
el SaaS).

## Endpoints

Contrato completo en [`openapi.yaml`](openapi.yaml).

| Método y ruta | Quién | Qué hace |
|---|---|---|
| `GET /salud` | nginx, monitoreo | `ok` si hay base de datos |
| `POST /v1/pairings` | app | crea la grabación de la sesión y un QR + código |
| `GET /v1/pairings/{id}` | app | estado del emparejamiento |
| `POST /v1/pairings/claim` | teléfono | canjea QR o código → token de grabación + número de 4 dígitos |
| `POST /v1/pairings/{id}/confirm` | app | confirma el número y activa el token del teléfono |
| `GET /v1/recordings/{id}` | app | estado, partes, huecos |
| `PUT /v1/recordings/{id}/attempt` | app | fija el intento de Moodle al empezar el examen (una vez) |
| `PUT /v1/recordings/{id}/frame` | teléfono | foto del encuadre (JPEG ≤ 60 000 bytes) |
| `GET /v1/recordings/{id}/frame` | app | la muestra al estudiante para confirmar el encuadre |
| `POST /v1/recordings/{id}/parts` | teléfono | URL firmada V4 `PUT` para la parte `n` |
| `POST /v1/recordings/{id}/parts/{n}/done` | teléfono | registra hash y hora del servidor |
| `POST /v1/recordings` | app | grabación del computador (perfil Laboratorio) + token de grabación |
| `POST /v1/recordings/{id}/finish` | app o teléfono | cierra; tras 2 min se une |
| `GET /ver?t=…` | docente (desde Moodle) | reproductor con URL del CDN firmada |
| `GET /descargar?t=…` | docente (desde Moodle) | redirige al CDN con `attachment` |

**Cierre automático (2026-12-23).** Si la app no avisa el fin (se cerró, falló la red), el servicio
cierra solo la grabación que lleva 5 min sin recibir video (`ONVUE_IDLE_SECS`; 15 min si todavía no
llegó ninguna parte, `ONVUE_IDLE_EMPTY_SECS`). Queda con `cierre_automatico`: si después llega más
video, se reabre y se une todo otra vez. Si el estudiante vuelve a abrir el examen (sesión nueva,
mismo intento), la grabación anterior pasa a `continuada` y sus partes van al principio del video
de la nueva. `bash deploy/estado-grabaciones.sh` lista las últimas y su estado.

Estados de una grabación: `pendiente → grabando → cerrando → procesando →
lista | sin_grabacion | fallida`.

### Rutas en el bucket

```
sitios/<sitio>/cursos/<curso>/cuestionarios/<cmid>/sesiones/<session_id>/
  partes/000001.webm …      partes de 10 s tal como las grabó el teléfono
  final.mp4                 H.264, 480p (pantalla del examen: hasta 900p), +faststart
  miniaturas/0001.jpg …     una por minuto
  manifiesto.json           hashes de partes y del MP4, horas, huecos
```

### Firmas sin archivo de clave

- **Subida (Cloud Storage V4):** la petición canónica se arma en
  `src/gcs.rs` y se firma con la API IAM Credentials `signBlob`, usando el
  token de la cuenta de la VM (servidor de metadatos). La región va fija
  (`ONVUE_BUCKET_REGION=us-east4`) porque la cuenta no tiene
  `storage.buckets.get`. Se firman `content-type` y
  `x-goog-content-length-range`, así la URL sólo sirve para ese tipo y tamaño.
- **Entrega (Cloud CDN):** HMAC-SHA1 con `URLPrefix` sobre la carpeta de la
  grabación (`src/cdn.rs`), 5 minutos, clave `ONVUE_CDN_KEY`.

### Huecos

La hora de cada parte es la del servidor cuando el teléfono pidió su URL.
`sin_video`: faltan números de parte. `hora_incierta`: hay video, pero entre
dos partes seguidas pasaron más de 30 s (por ejemplo, se guardaron sin conexión
y se subieron después). En la etapa 1 un corte no bloquea el examen.

## Configuración

Variables en [`deploy/onvue.env.example`](deploy/onvue.env.example). Las
obligatorias: `DATABASE_URL`, `ONVUE_SAAS_PUBLIC_KEYS`, `ONVUE_CDN_KEY`. Los
valores secretos viven en Secret Manager (`onvue-db-password`,
`onvue-cdn-key`) y nunca en el repositorio.

## Desarrollo

```bash
cargo build
# Las pruebas crean una base por prueba en el PostgreSQL de DATABASE_URL.
DATABASE_URL=postgres://localhost/postgres cargo test --workspace
# Con ffmpeg y ffprobe instalados (en el servidor):
DATABASE_URL=… cargo test -- --ignored ffmpeg_real
cargo fmt -p qawana-onvue --check
cargo clippy --workspace --all-targets -- -D warnings
```

`crates/qawana-license` es una **copia** del crate del monorepo
(`rust_qawana/crates/qawana-license`), igual que en Qawana-Dashboard y
Qawana-App: el código fuente es idéntico y sólo cambia el `Cargo.toml`. Por eso
`cargo fmt` se corre sólo sobre `qawana-onvue`.

El teléfono llama por `https://mobile.qawana.app/v1/…` (nginx de esa página pasa
`/v1/pairings/claim` y `/v1/recordings/…` aquí, sin CORS); el video va directo al bucket.

## Despliegue

`bash deploy/publicar-onvue.sh` desde el Mac: sube el último commit y corre
[`deploy/servidor.sh`](deploy/servidor.sh) en la VM (respaldo y `volver.sh`, imagen,
secretos de Secret Manager sin mostrarlos, Quadlet, nginx y pruebas de humo).

- [`Containerfile`](Containerfile): imagen con el binario y ffmpeg de Debian.
- [`deploy/qawana-onvue.container`](deploy/qawana-onvue.container): unidad
  Quadlet para podman + systemd (red del host para llegar al servidor de
  metadatos y a Cloud SQL; escucha en 127.0.0.1:8090).
- [`deploy/nginx-onvue.qawana.app.conf`](deploy/nginx-onvue.qawana.app.conf):
  proxy de nginx con el certificado de Let's Encrypt que ya existe.

## Pendiente

- **Despliegue**: script listo (`deploy/publicar-onvue.sh`); lo corre Casen.
- **CDN:** confirmar en producción que Cloud CDN deja pasar
  `response-content-disposition` con la firma `URLPrefix`; si no, poner la
  descarga en un objeto con `Content-Disposition` propio.
- **Bucket:** CORS sólo para `mobile.qawana.app` (PUT con `content-type` y
  `x-goog-content-length-range`) y reglas de ciclo de vida (partes a 7 días,
  Nearline a 30, borrado a 1 año), retención legal.
- **SaaS:** estado por intento para Moodle (`docs/token-acceso-saas.md`). El token
  `recording_access` y los ids en `exam_session` ya están (SaaS `c40a1ba`).
- **Plugin de Moodle:** hecho en 0.9.0 (monorepo, sin publicar): `second_camera`
  (`off` | `recommended` | `required`), capacidades `viewrecordings` y `downloadrecordings`, rol
  «Revisor Qawana» y columna «Grabación lateral» (Ver / Descargar). El estado por intento no se
  muestra en la columna: lo muestra `/ver` al abrirla. Teléfono
  (`apps/registro-movil/src/segunda/`) y app (`screens/SegundaCamara.jsx`) ya están en el monorepo.
- Marca de agua en los metadatos del MP4 descargado (hoy sólo en el nombre).
