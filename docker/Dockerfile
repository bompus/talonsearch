# The image of the server. It takes the programs from the archives of a release and compiles nothing:
#   VERSION=$(awk -F'"' '/^version =/{print $2; exit}' Cargo.toml)
#   docker build --build-arg "VERSION=$VERSION" -t talonsearch --build-context health=docker \
#     -f docker/Dockerfile <folder>
# <folder> has talonsearch-v<VERSION>-linux-x64.tar.gz, or the one for linux-arm64 on such a machine.
# For a build of your own, scripts/make-archive.sh makes that file. See docs/install.md for the full steps.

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
COPY --from=health health.sh /usr/local/bin/talonsearch-health
# A new volume gets the owner of this folder.
COPY --from=files --chown=10001:10001 /data /data
USER 10001:10001
WORKDIR /data
VOLUME /data
# The server has no login. On its own machine it listens on loopback only, but in a container
# `docker run -p` could not reach that. So whoever can reach the container can read, write and delete:
# the other containers on its network, with `--network host` the whole network of the machine, and
# whomever `-p` lets in. Publish the port as `-p 127.0.0.1:7700:7700`.
ENV TALONSEARCH_DATA_DIR=/data TALONSEARCH_HTTP=0.0.0.0:7700
EXPOSE 7700
# The first process of a container ignores SIGTERM unless it has a handler, and the server needs none:
# a finished write survives a kill.
STOPSIGNAL SIGKILL
HEALTHCHECK --interval=10s --timeout=3s --start-period=30s --start-interval=1s \
  CMD ["bash", "/usr/local/bin/talonsearch-health"]
CMD ["talonsearchd"]
