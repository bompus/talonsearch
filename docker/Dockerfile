# The image of the server. It takes the programs from the archives of a release and compiles nothing:
#   docker build --build-arg VERSION=0.1.0 -t talonsearch -f docker/Dockerfile <folder>
# <folder> has talonsearch-v0.1.0-linux-x64.tar.gz, or the one for linux-arm64 on such a machine.
# For a build of your own, scripts/make-archive.sh makes that file.

# Runs on the machine that builds, whatever the image is for, so no emulator is needed.
FROM --platform=$BUILDPLATFORM debian:13-slim AS files
ARG TARGETARCH
ARG VERSION
COPY talonsearch-v${VERSION}-linux-*.tar.gz /archives/
RUN case "$TARGETARCH" in amd64) cpu=x64 ;; *) cpu="$TARGETARCH" ;; esac \
  && mkdir -p /image/usr/local/bin /image/usr/share/licenses/talonsearch /data \
  && tar -xzf "/archives/talonsearch-v$VERSION-linux-$cpu.tar.gz" --no-same-owner -C /archives \
  && mv /archives/talonsearch /archives/talonsearchd /image/usr/local/bin/ \
  && mv /archives/LICENSE* /image/usr/share/licenses/talonsearch/

FROM debian:13-slim
LABEL org.opencontainers.image.title="TalonSearch" \
  org.opencontainers.image.description="Fast full-text search server" \
  org.opencontainers.image.source="https://github.com/bompus/talonsearch" \
  org.opencontainers.image.licenses="MIT"
COPY --from=files /image/ /
# A new volume gets the owner of this folder.
COPY --from=files --chown=10001:10001 /data /data
USER 10001:10001
WORKDIR /data
VOLUME /data
# Reachable from outside the container. Whether from outside the machine too, `docker run -p` decides.
ENV TALONSEARCH_DATA_DIR=/data TALONSEARCH_HTTP=0.0.0.0:7700
EXPOSE 7700
# The first process of a container ignores SIGTERM unless it has a handler, and the server needs none:
# a finished write survives a kill.
STOPSIGNAL SIGKILL
HEALTHCHECK --interval=10s --timeout=3s --start-period=30s --start-interval=1s \
  CMD ["bash", "-c", "exec 3<>/dev/tcp/127.0.0.1/7700 && printf 'GET /health HTTP/1.0\\r\\n\\r\\n' >&3 && grep -q '\"ok\":true' <&3"]
CMD ["talonsearchd"]
