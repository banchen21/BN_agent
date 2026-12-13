FROM debian:bookworm-slim

RUN sed -i 's|deb.debian.org|mirrors.tuna.tsinghua.edu.cn|g' /etc/apt/sources.list.d/debian.sources \
    && apt-get update -qq \
    && apt-get install -y --no-install-recommends ca-certificates libssl3 \
    && rm -rf /var/lib/apt/lists/*

WORKDIR /app
COPY main-app /app/main-app
COPY plugins/ /app/plugins/

RUN mkdir -p /app/data /app/logs /app/deploy/livekit

EXPOSE 18080 18443
CMD ["/app/main-app"]

