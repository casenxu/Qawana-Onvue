-- Foto del encuadre del teléfono (JPEG pequeño): la app de escritorio la muestra al
-- estudiante para que confirme que se ven él, la mesa y el computador. Sólo la última.
ALTER TABLE grabaciones ADD COLUMN encuadre BYTEA, ADD COLUMN encuadre_en TIMESTAMPTZ;
