#!/bin/bash
# Publica el servicio de grabaciones en onvue.qawana.app. Correr en el Mac desde la raíz de
# este repositorio: bash deploy/publicar-onvue.sh
# Sube el último commit (git archive, sin archivos sin commit) y corre deploy/servidor.sh en la VM.
set -euo pipefail
cd "$(dirname "$0")/.."
echo "== Código ($(git rev-parse --short HEAD)) a la VM"
ssh onvue "sudo rm -rf /opt/qawana-onvue-src && sudo mkdir -p /opt/qawana-onvue-src"
git archive --format=tar HEAD | ssh onvue "sudo tar xf - -C /opt/qawana-onvue-src"
ssh -t onvue "sudo bash /opt/qawana-onvue-src/deploy/servidor.sh"
