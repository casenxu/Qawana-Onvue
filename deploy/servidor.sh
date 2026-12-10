#!/bin/bash
# Despliega el servicio de grabaciones en la VM onvue-qawana-app. Corre como root en la VM,
# desde la copia del repositorio que deja publicar-onvue.sh en /opt/qawana-onvue-src.
#
# - Los secretos (onvue-db-password, onvue-cdn-key) se leen de Secret Manager con la cuenta
#   de la VM y van directo a /srv/onvue/config/onvue.env (600). Nunca se imprimen.
# - Respalda la imagen anterior (localhost/qawana-onvue:anterior), el onvue.env y la
#   configuración de nginx en /root/respaldo-onvue-<fecha>/, con volver.sh para deshacer.
set -euo pipefail
SRC=/opt/qawana-onvue-src
FECHA=$(date -u +%Y%m%dT%H%M%SZ)
RESP=/root/respaldo-onvue-$FECHA
CONF=/srv/onvue/config/onvue.env
mkdir -p "$RESP" /srv/onvue/config /srv/onvue/trabajo
chmod 700 "$RESP" /srv/onvue/config

echo "== 1/6 Respaldo en $RESP"
NGINX_CONF=$(grep -ls "server_name onvue.qawana.app" /etc/nginx/conf.d/*.conf || true)
[ -n "$NGINX_CONF" ] && cp -a $NGINX_CONF "$RESP/"
[ -f "$CONF" ] && cp -a "$CONF" "$RESP/"
if podman image exists localhost/qawana-onvue:latest; then
  podman tag localhost/qawana-onvue:latest localhost/qawana-onvue:anterior
fi
cat > "$RESP/volver.sh" <<VOLVER
#!/bin/bash
# Vuelve a lo que había antes del despliegue $FECHA.
set -euo pipefail
if podman image exists localhost/qawana-onvue:anterior; then
  podman tag localhost/qawana-onvue:anterior localhost/qawana-onvue:latest
  systemctl restart qawana-onvue
else
  systemctl stop qawana-onvue || true
fi
for f in $RESP/*.conf; do [ -e "\$f" ] && cp -a "\$f" /etc/nginx/conf.d/; done
[ -f $RESP/onvue.env ] && cp -a $RESP/onvue.env $CONF
nginx -t && systemctl reload nginx
echo "Listo: versión anterior restaurada."
VOLVER
chmod 700 "$RESP/volver.sh"

echo "== 2/6 Imagen (la primera vez tarda varios minutos)"
podman build -t localhost/qawana-onvue:latest -f "$SRC/Containerfile" "$SRC"

echo "== 3/6 Configuración (secretos sin mostrarlos)"
DB_PASS=$(gcloud secrets versions access latest --secret=onvue-db-password --project=exdu-qawana)
CDN_KEY=$(gcloud secrets versions access latest --secret=onvue-cdn-key --project=exdu-qawana)
DB_PASS_URI=$(jq -rn --arg p "$DB_PASS" '$p|@uri')
SAAS_KEYS=$(curl -fsS https://dashboard.qawana.app/v1/keys | jq -r '[.keys[].public_key] | join(",")')
[ -n "$SAAS_KEYS" ] || { echo "No se pudieron leer las claves del SaaS"; exit 1; }
umask 077
cat > "$CONF.nuevo" <<ENV
ONVUE_BIND=127.0.0.1:8090
ONVUE_PUBLIC_URL=https://onvue.qawana.app
ONVUE_MOBILE_URL=https://mobile.qawana.app/segunda-camara
DATABASE_URL=postgres://onvue:$DB_PASS_URI@10.199.160.3:5432/onvue?sslmode=require
ONVUE_BUCKET=qawana-onvue-grabaciones
ONVUE_BUCKET_REGION=us-east4
ONVUE_CDN_URL=https://video.qawana.app
ONVUE_CDN_KEY_NAME=onvue-key-1
ONVUE_CDN_KEY=$CDN_KEY
ONVUE_SAAS_PUBLIC_KEYS=$SAAS_KEYS
ONVUE_WORK_DIR=/srv/onvue/trabajo
RUST_LOG=info
ENV
unset DB_PASS DB_PASS_URI
chmod 600 "$CONF.nuevo" && mv "$CONF.nuevo" "$CONF"
umask 022

echo "== 4/6 Servicio (Quadlet; las migraciones corren al arrancar)"
install -m 644 "$SRC/deploy/qawana-onvue.container" /etc/containers/systemd/qawana-onvue.container
chown 10001 /srv/onvue/trabajo
systemctl daemon-reload
systemctl restart qawana-onvue
for i in $(seq 1 60); do
  curl -fsS http://127.0.0.1:8090/salud >/dev/null 2>&1 && break
  sleep 2
done
if ! curl -fsS http://127.0.0.1:8090/salud; then
  echo; echo "El servicio no responde. Últimas líneas:"; journalctl -u qawana-onvue -n 40 --no-pager
  echo "Para volver: sudo bash $RESP/volver.sh"; exit 1
fi
echo

echo "== 5/6 nginx"
DEST=${NGINX_CONF:-/etc/nginx/conf.d/onvue.conf}
DEST=$(echo "$DEST" | head -1)
cp "$SRC/deploy/nginx-onvue.qawana.app.conf" "$DEST"
for otro in $(grep -ls "server_name onvue.qawana.app" /etc/nginx/conf.d/*.conf); do
  [ "$otro" = "$DEST" ] || mv "$otro" "$RESP/$(basename "$otro").retirado"
done
if ! nginx -t; then
  echo "nginx -t falló: se restaura la configuración anterior."
  bash "$RESP/volver.sh"; exit 1
fi
systemctl reload nginx

echo "== 6/6 Pruebas"
FALLAS=0
prueba() { if "$@"; then :; else echo "  FALLÓ: $*"; FALLAS=$((FALLAS+1)); fi; }
salud() { curl -fsS https://onvue.qawana.app/salud >/dev/null && echo "  https://onvue.qawana.app/salud: ok"; }
prueba salud

# ffmpeg de la imagen: partes WebM (VP8) → MP4 H.264, como al unir.
ffmpeg_real() {
  podman run --rm --entrypoint sh localhost/qawana-onvue:latest -c \
    'cd /tmp && ffmpeg -loglevel error -f lavfi -i testsrc=size=854x480:rate=15 -t 3 -c:v libvpx -b:v 500k p.webm \
     && ffmpeg -loglevel error -i p.webm -c:v libx264 -preset veryfast -movflags +faststart -an f.mp4 \
     && ffprobe -v error -show_entries stream=codec_name -of csv=p=0 f.mp4' | grep -q h264 \
    && echo "  ffmpeg en la imagen (WebM → MP4 H.264): ok"
}
prueba ffmpeg_real

B=qawana-onvue-grabaciones
OBJ=pruebas/humo-$FECHA.txt
SUBIDO=0
PENDIENTES=0
# Cuenta de la VM. gcloud en una VM no firma URLs con las credenciales del servidor de metadatos:
# hay que suplantar a la misma cuenta (firma con signBlob, como hace el servicio).
SA=$(curl -fsS -H 'Metadata-Flavor: Google' \
  http://metadata.google.internal/computeMetadata/v1/instance/service-accounts/default/email)
# Muestra el error real de un comando (sin URLs firmadas ni claves), sangrado.
detalle() { grep -v '^WARNING' "$1" | sed -E 's#(Signature|X-Goog-Signature)=[^& ]+#\1=…#g' | head -c 600 | sed 's/^/      /'; echo; }

# Subida por URL firmada V4 (PUT), como el teléfono.
subida_firmada() {
  local url code
  if ! url=$(gcloud storage sign-url "gs://$B/$OBJ" --http-verb=PUT --duration=2m --region=us-east4 \
        --headers=content-type=text/plain --impersonate-service-account="$SA" \
        --format='value(signed_url)' 2>/tmp/onvue-humo.err) || [ -z "$url" ]; then
    echo "    No se pudo firmar la URL con $SA (¿roles/iam.serviceAccountTokenCreator sobre sí misma?):"
    detalle /tmp/onvue-humo.err; return 1
  fi
  code=$(curl -sS -o /tmp/onvue-humo.err -w '%{http_code}' -X PUT -H 'content-type: text/plain' \
    --data-binary "humo $FECHA" "$url" 2>>/tmp/onvue-humo.err) || true
  if [ "$code" = 200 ]; then SUBIDO=1; echo "  PUT por URL firmada al bucket: ok"; return 0; fi
  echo "    El bucket respondió $code:"; detalle /tmp/onvue-humo.err; return 1
}
prueba subida_firmada

# ¿El balanceador de video.qawana.app ya tiene su certificado administrado? Mientras está en
# PROVISIONING el TLS se corta (curl 35) y las pruebas del CDN quedan pendientes, no fallidas.
cdn_listo() {
  local rc=0
  curl -sS -o /dev/null --max-time 10 https://video.qawana.app/ 2>/tmp/onvue-humo.err || rc=$?
  case $rc in
    0|22) return 0 ;;
    35|60) echo "  PENDIENTE: video.qawana.app aún no termina el TLS (certificado administrado en PROVISIONING;"
           echo "    tarda hasta 60 min después de apuntar el DNS). Vuelve a correr el despliegue más tarde."
           return 1 ;;
    *) echo "  PENDIENTE: video.qawana.app no responde (curl $rc):"; detalle /tmp/onvue-humo.err; return 1 ;;
  esac
}

# Cloud CDN: URL firmada con URLPrefix (HMAC-SHA1 con la clave onvue-key-1, sin mostrarla).
# Se firma con python3 (la VM no trae openssl).
cdn_firmada() {
  local pref exp msg sig code
  pref=$(printf '%s' "https://video.qawana.app/pruebas/" | base64 -w0 | tr '+/' '-_')
  exp=$(( $(date +%s) + 120 ))
  msg="URLPrefix=$pref&Expires=$exp&KeyName=onvue-key-1"
  sig=$(CDN_KEY="$CDN_KEY" MSG="$msg" python3 -c '
import base64, hashlib, hmac, os
k = base64.urlsafe_b64decode(os.environ["CDN_KEY"].strip() + "==")
print(base64.urlsafe_b64encode(hmac.new(k, os.environ["MSG"].encode(), hashlib.sha1).digest()).decode())')
  code=$(curl -sS -o /tmp/onvue-humo.body -w '%{http_code}' "https://video.qawana.app/$OBJ?$msg&Signature=$sig" \
    2>/tmp/onvue-humo.err) || true
  if [ "$code" = 200 ] && [ "$(cat /tmp/onvue-humo.body)" = "humo $FECHA" ]; then
    echo "  URL firmada del CDN (video.qawana.app): ok"; return 0
  fi
  echo "    El CDN respondió $code con firma (403: la clave onvue-key-1 no está en el backend bucket o no coincide con el secreto):"
  head -c 300 /tmp/onvue-humo.body | sed 's/^/      /'; echo; detalle /tmp/onvue-humo.err; return 1
}
sin_firma() {
  local c; c=$(curl -s -o /dev/null -w '%{http_code}' "https://video.qawana.app/$OBJ")
  [ "$c" = 403 ] && echo "  Sin firma el CDN responde 403: ok" || { echo "    Sin firma respondió $c (debe ser 403)"; return 1; }
}
if [ "$SUBIDO" = 1 ] && cdn_listo; then
  prueba cdn_firmada
  prueba sin_firma
elif [ "$SUBIDO" = 1 ]; then
  PENDIENTES=$((PENDIENTES+2))
fi
if [ "$SUBIDO" = 1 ]; then
  if gcloud storage rm "gs://$B/$OBJ" --quiet >/dev/null 2>/tmp/onvue-humo.err; then
    echo "  Objeto de prueba borrado"
  else
    echo "  No pude borrar gs://$B/$OBJ:"; detalle /tmp/onvue-humo.err
  fi
fi
rm -f /tmp/onvue-humo.err /tmp/onvue-humo.body
unset CDN_KEY

systemctl is-active --quiet qawana-onvue && echo "  qawana-onvue activo (arranca con el servidor vía Quadlet)"
echo
if [ "$FALLAS" -gt 0 ]; then
  echo "Desplegado con $FALLAS prueba(s) fallida(s); revisa arriba. Para volver atrás: sudo bash $RESP/volver.sh"
  exit 2
fi
if [ "$PENDIENTES" -gt 0 ]; then
  echo "Desplegado; $PENDIENTES prueba(s) del CDN pendientes hasta que video.qawana.app tenga certificado."
  echo "Para volver atrás: sudo bash $RESP/volver.sh"
  exit 0
fi
echo "Listo. Para volver atrás: sudo bash $RESP/volver.sh"
