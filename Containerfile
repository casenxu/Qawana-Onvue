# Servicio de grabaciones de Qawana. Contexto: la raíz de este repositorio.
#   podman build -t localhost/qawana-onvue -f Containerfile .
ARG REG=docker.io/library
FROM ${REG}/rust:1-slim-bookworm AS rust
RUN apt-get update && apt-get install -y --no-install-recommends pkg-config ca-certificates && rm -rf /var/lib/apt/lists/*
WORKDIR /src
COPY . .
ENV CARGO_TARGET_DIR=/src/target
RUN --mount=type=cache,target=/usr/local/cargo/registry \
    --mount=type=cache,target=/src/target \
    cargo build --release --locked \
 && mkdir -p /out && cp /src/target/release/qawana-onvue /out/

FROM ${REG}/debian:bookworm-slim
# ffmpeg de Debian trae libx264 (salida) y libvpx (partes WebM de Android).
RUN apt-get update && apt-get install -y --no-install-recommends ca-certificates curl ffmpeg \
 && rm -rf /var/lib/apt/lists/* \
 && useradd --system --uid 10001 qawana \
 && mkdir -p /srv/onvue/trabajo && chown qawana /srv/onvue/trabajo
COPY --from=rust /out/qawana-onvue /app/qawana-onvue
USER qawana
ENV ONVUE_BIND=0.0.0.0:8090 ONVUE_WORK_DIR=/srv/onvue/trabajo
EXPOSE 8090
HEALTHCHECK --interval=15s --timeout=3s --retries=5 CMD curl -fsS http://127.0.0.1:8090/salud || exit 1
CMD ["/app/qawana-onvue"]
