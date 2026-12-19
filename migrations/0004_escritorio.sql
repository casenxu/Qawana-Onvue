-- Grabación del computador (perfil Laboratorio, Casen 2026-12-18): la app de escritorio graba
-- todo el examen y lo sube aquí, igual que el teléfono, con su propio token de grabación.
-- Una sesión puede tener las dos: la del teléfono (segunda cámara) y la del computador.
ALTER TABLE grabaciones
    ADD COLUMN fuente TEXT NOT NULL DEFAULT 'telefono' CHECK (fuente IN ('telefono', 'escritorio')),
    -- El computador graba con micrófono; el teléfono, sin audio.
    ADD COLUMN con_audio BOOLEAN NOT NULL DEFAULT false,
    -- Días que se guarda el video después de unirlo (NULL = sin vencimiento propio).
    ADD COLUMN retencion_dias INT CHECK (retencion_dias IS NULL OR retencion_dias BETWEEN 1 AND 3650),
    ADD COLUMN vence_en TIMESTAMPTZ;

ALTER TABLE grabaciones DROP CONSTRAINT grabaciones_session_id_key;
CREATE UNIQUE INDEX grabaciones_sesion_fuente ON grabaciones (session_id, fuente);
DROP INDEX grabaciones_intento;
CREATE UNIQUE INDEX grabaciones_intento ON grabaciones (site_id, attempt_id, fuente);

-- `vencida`: pasó su retención y el video se borró del bucket.
ALTER TABLE grabaciones DROP CONSTRAINT grabaciones_estado_check;
ALTER TABLE grabaciones ADD CONSTRAINT grabaciones_estado_check
    CHECK (estado IN ('pendiente', 'grabando', 'cerrando', 'procesando', 'lista', 'sin_grabacion', 'fallida', 'vencida'));
CREATE INDEX grabaciones_por_vencer ON grabaciones (vence_en) WHERE estado = 'lista' AND vence_en IS NOT NULL;
