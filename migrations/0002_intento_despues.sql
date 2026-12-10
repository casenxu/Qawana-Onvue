-- La app empareja el teléfono antes de que exista el intento de Moodle (se crea al
-- pulsar «Comenzar» en la ficha), así que el intento se fija después con
-- PUT /v1/recordings/{id}/attempt. Las carpetas del bucket van por sesión.
ALTER TABLE grabaciones ALTER COLUMN attempt_id DROP NOT NULL;
