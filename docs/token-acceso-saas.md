# Token de vista y descarga (`recording_access`): lo que necesita el SaaS

Propuesta, **sin implementar en el SaaS todavía**. El servicio de grabaciones
ya la verifica (`src/acceso.rs`).

## Por qué lo firma el SaaS y no el plugin

El servicio no tiene cuentas. El plugin de Moodle ya se autentica con el SaaS
(`X-Qawana-Site` + `siteSecret`), y el SaaS ya firma tokens `qw1` con su clave
Ed25519 (`GET /v1/keys`). Si el plugin firmara con una clave propia, el
servicio tendría que conocer la clave de cada Moodle. Así sólo necesita las
claves públicas del SaaS (`ONVUE_SAAS_PUBLIC_KEYS`), igual que con
`exam_session`.

## Flujo

1. El docente pulsa «Ver» (o «Descargar») en el reporte del cuestionario.
2. El plugin comprueba la capacidad `quizaccess/qawana:viewrecordings`
   (o `:downloadrecordings`) en el contexto del cuestionario.
3. El plugin llama al SaaS y recibe un token de 60 s.
4. El plugin redirige a `https://onvue.qawana.app/ver?t=<token>`
   (o `/descargar?t=<token>`).
5. El servicio verifica firma, tipo, vigencia, `aud` y `action`, consume el
   `jti` (un solo uso), registra la auditoría y abre el reproductor o redirige
   al CDN.

## Endpoint nuevo del SaaS

```
POST /v1/recordings/access-tokens
X-Qawana-Site: <site_id>
Authorization: Bearer <site_secret>
Content-Type: application/json

{ "attempt_id": 900, "moodle_user_id": 77, "action": "view" }
```

Respuesta `201`:

```json
{ "token": "qw1.…", "url": "https://onvue.qawana.app/ver?t=qw1.…", "expires_at": 1765376460 }
```

Reglas del SaaS:

- `site_id` e `institution_id` salen de la autenticación del sitio, nunca del
  cuerpo.
- La licencia debe permitir la función (por ejemplo `second_camera` en
  `features`) y el sitio debe estar activo.
- `action` ∈ `view`, `download`. El SaaS confía en que el plugin comprobó la
  capacidad; queda registrado en el SaaS quién lo pidió.
- Para el panel (revisor o administrador de la institución) el SaaS firma el
  mismo token con `moodle_user_id = 0` y `panel_user = <id del usuario del panel>`.

## Claims

| Claim | Tipo | Valor |
|---|---|---|
| `typ` | string | `recording_access` |
| `kid` | string | `key_id` de la clave del SaaS |
| `jti` | string | aleatorio, 16 a 128 caracteres; un solo uso |
| `aud` | string | `https://onvue.qawana.app` (URL pública del servicio) |
| `site_id` | string | sitio autenticado |
| `institution_id` | string | institución del sitio |
| `attempt_id` | int | id del intento de Moodle |
| `moodle_user_id` | int | quien mira o descarga (0 si viene del panel) |
| `panel_user` | string, opcional | id del usuario del panel |
| `action` | string | `view` o `download` |
| `iat`, `exp` | int | segundos Unix; `exp - iat` ≤ 120 (se recomienda 60) |

Firma igual que los demás `qw1` (`qawana_license::sign`). Conviene agregar a
`crates/qawana-license` la estructura `RecordingAccessClaims` y la constante
`TYP_RECORDING_ACCESS` para que las tres copias del crate la compartan; hoy
vive en `src/acceso.rs` de este servicio para no cambiar el crate compartido.

## Lo que también falta en el SaaS o en el plugin

- **Ids del intento en `exam_session`.** ✅ Desde el commit `c40a1ba` del SaaS
  (sin desplegar) el token trae `cmid` y, si `attempt_url` tiene `attempt=`,
  `attempt_id`; este servicio los prefiere a los de la app y exige que
  coincidan (`acceso::intento_de_sesion`). Falta `course_id`: el SaaS no lo
  conoce, así que lo sigue mandando la app.
- **Estado para el reporte de Moodle.** Para la columna «Grabación lateral»
  (grabando, procesando, lista, con huecos, sin grabación) el plugin necesita
  consultar el estado por intento. Propuesta: el SaaS expone
  `GET /v1/recordings/status?attempt_ids=…` y lo pide al servicio con un
  secreto compartido, o el servicio publica un endpoint firmado. Por decidir.

## Grabación del computador (perfil Laboratorio, 2026-12-18)

El cuerpo de `POST /v1/recordings/access-tokens` acepta `"source": "desktop"` y el token lleva
entonces el claim `"source": "desktop"`: el servicio abre la grabación `escritorio` del intento
(la que hizo la app de escritorio) en vez de la del teléfono. Sin `source` todo queda como antes
(el claim no se escribe y vale `phone`). Implementado en el SaaS
(`src/http/handlers/v1/recording_access.rs`) y en el plugin 0.10.0 (`recording.php?source=desktop`).
