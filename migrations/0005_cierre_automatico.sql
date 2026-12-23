-- Grabaciones que quedaban «en curso» con el examen ya terminado (Casen, 2026-12-23): el cierre
-- dependía de que la app avisara. Ahora el servicio también cierra solo la que deja de recibir
-- video, y une en un mismo video lo grabado cuando el estudiante vuelve a abrir el examen.
ALTER TABLE grabaciones
    -- Última señal de quien graba: token, foto del encuadre o parte. Hora del servidor.
    ADD COLUMN ultima_actividad TIMESTAMPTZ NOT NULL DEFAULT now(),
    -- La cerró el servicio, no la app: si vuelve a llegar video se reabre y se une de nuevo.
    ADD COLUMN cierre_automatico BOOLEAN NOT NULL DEFAULT false,
    -- El mismo intento siguió en otra sesión: sus partes van en el video de esa grabación.
    ADD COLUMN continua_en UUID REFERENCES grabaciones (id) ON DELETE SET NULL;

UPDATE grabaciones g SET ultima_actividad = COALESCE(
    (SELECT max(COALESCE(p.subida_en, p.pedida_en)) FROM partes p WHERE p.grabacion_id = g.id), g.creada_en);

ALTER TABLE grabaciones DROP CONSTRAINT grabaciones_estado_check;
ALTER TABLE grabaciones ADD CONSTRAINT grabaciones_estado_check
    CHECK (estado IN ('pendiente', 'grabando', 'cerrando', 'procesando', 'lista', 'sin_grabacion', 'fallida',
                      'vencida', 'continuada'));
CREATE INDEX grabaciones_continuadas ON grabaciones (continua_en) WHERE continua_en IS NOT NULL;
