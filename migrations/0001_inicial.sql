-- Esquema inicial del servicio de grabaciones (etapa 1).
-- Sólo identificadores de Moodle y del SaaS: ningún nombre ni correo.
-- Todas las horas son del servidor (now() de PostgreSQL o del proceso), nunca del teléfono.

-- Una grabación por sesión de examen del SaaS.
CREATE TABLE grabaciones (
    id                   UUID PRIMARY KEY,
    session_id           TEXT NOT NULL UNIQUE,
    institution_id       TEXT NOT NULL,
    site_id              TEXT NOT NULL,
    moodle_user_id       BIGINT NOT NULL,
    course_id            BIGINT NOT NULL,
    quiz_id              BIGINT NOT NULL,
    cmid                 BIGINT NOT NULL,
    attempt_id           BIGINT NOT NULL,
    -- pendiente → grabando → cerrando → procesando → lista | sin_grabacion | fallida
    estado               TEXT NOT NULL DEFAULT 'pendiente'
                         CHECK (estado IN ('pendiente', 'grabando', 'cerrando', 'procesando',
                                           'lista', 'sin_grabacion', 'fallida')),
    -- Hash del token de grabación del teléfono (sha256 hex) y su vencimiento.
    token_grabacion_hash TEXT UNIQUE,
    token_grabacion_exp  TIMESTAMPTZ,
    creada_en            TIMESTAMPTZ NOT NULL DEFAULT now(),
    cierre_pedido_en     TIMESTAMPTZ,
    procesada_en         TIMESTAMPTZ,
    intentos_union       INT NOT NULL DEFAULT 0,
    error_union          TEXT,
    -- Resultado de la unión.
    final_sha256         TEXT,
    final_bytes          BIGINT,
    duracion_seg         DOUBLE PRECISION,
    miniaturas           INT,
    huecos               JSONB NOT NULL DEFAULT '[]'::jsonb
);
CREATE UNIQUE INDEX grabaciones_intento ON grabaciones (site_id, attempt_id);
CREATE INDEX grabaciones_pendientes ON grabaciones (estado, cierre_pedido_en)
    WHERE estado IN ('grabando', 'cerrando', 'procesando');

-- Emparejamientos del teléfono (QR o código corto). Un solo uso, 15 min.
CREATE TABLE emparejamientos (
    id                  UUID PRIMARY KEY,
    grabacion_id        UUID NOT NULL REFERENCES grabaciones (id) ON DELETE CASCADE,
    qr_hash             TEXT NOT NULL UNIQUE,
    codigo_hash         TEXT NOT NULL UNIQUE,
    -- Se genera al canjear; el teléfono lo muestra y el estudiante lo escribe en la app.
    numero_confirmacion TEXT,
    -- Hash del token de grabación entregado al canjear; se activa al confirmar.
    token_hash          TEXT UNIQUE,
    -- pendiente → canjeado → confirmado | cancelado
    estado              TEXT NOT NULL DEFAULT 'pendiente'
                        CHECK (estado IN ('pendiente', 'canjeado', 'confirmado', 'cancelado')),
    intentos_confirmar  INT NOT NULL DEFAULT 0,
    creado_en           TIMESTAMPTZ NOT NULL DEFAULT now(),
    vence_en            TIMESTAMPTZ NOT NULL,
    canjeado_en         TIMESTAMPTZ,
    confirmado_en       TIMESTAMPTZ
);
CREATE INDEX emparejamientos_grabacion ON emparejamientos (grabacion_id);

-- Partes de ~10 s que sube el teléfono.
CREATE TABLE partes (
    grabacion_id   UUID NOT NULL REFERENCES grabaciones (id) ON DELETE CASCADE,
    numero         INT NOT NULL CHECK (numero BETWEEN 1 AND 999999),
    objeto         TEXT NOT NULL,
    tipo           TEXT NOT NULL,
    bytes_max      BIGINT NOT NULL,
    pedida_en      TIMESTAMPTZ NOT NULL DEFAULT now(),
    subida_en      TIMESTAMPTZ,
    sha256         TEXT,
    bytes          BIGINT,
    PRIMARY KEY (grabacion_id, numero)
);

-- Tokens de vista/descarga ya usados (anti-repetición por jti).
CREATE TABLE jti_usados (
    jti       TEXT PRIMARY KEY,
    vence_en  TIMESTAMPTZ NOT NULL
);

-- Auditoría de cada vista y descarga (cadena de custodia).
CREATE TABLE auditoria (
    id              BIGSERIAL PRIMARY KEY,
    grabacion_id    UUID NOT NULL REFERENCES grabaciones (id) ON DELETE CASCADE,
    accion          TEXT NOT NULL CHECK (accion IN ('view', 'download')),
    site_id         TEXT NOT NULL,
    moodle_user_id  BIGINT NOT NULL,
    jti             TEXT NOT NULL,
    ip              TEXT,
    agente          TEXT,
    en              TIMESTAMPTZ NOT NULL DEFAULT now()
);
CREATE INDEX auditoria_grabacion ON auditoria (grabacion_id, en);
