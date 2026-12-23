#!/bin/bash
# Muestra las últimas 20 grabaciones y en qué estado están. Sólo lee; no muestra claves ni nombres.
# Correr en el Mac desde la raíz de este repositorio: bash deploy/estado-grabaciones.sh
set -euo pipefail
SQL="SELECT to_char(g.creada_en AT TIME ZONE 'America/Guayaquil', 'DD/MM HH24:MI') AS inicio,
 g.attempt_id AS intento,
 CASE WHEN g.fuente = 'telefono' THEN 'camara lateral' WHEN g.con_audio THEN 'camara' ELSE 'pantalla' END AS tipo,
 g.estado, (SELECT count(*) FROM partes p WHERE p.grabacion_id = g.id AND p.subida_en IS NOT NULL) AS partes,
 to_char((SELECT max(p.subida_en) FROM partes p WHERE p.grabacion_id = g.id) AT TIME ZONE 'America/Guayaquil', 'DD/MM HH24:MI') AS ultimo_video,
 round(g.duracion_seg) AS segundos, left(g.error_union, 60) AS error
 FROM grabaciones g ORDER BY g.creada_en DESC LIMIT 20"
printf '%s' "$SQL" | ssh onvue "sudo podman run --rm -i --network host --env-file /srv/onvue/config/onvue.env \
  docker.io/library/postgres:17-alpine sh -c 'psql \"\$DATABASE_URL\" -P pager=off -f -'"
