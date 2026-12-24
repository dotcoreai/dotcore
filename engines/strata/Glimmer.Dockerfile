# check=skip=InvalidDefaultArgInFrom
# The pinned Glimmer path is independent of the other Strata launchers and their image identities.
ARG AMD64_IMAGE
ARG CONTROL_URL
ARG CONTROL_CHECKSUM
ARG GLIMMER_URL
ARG GLIMMER_CHECKSUM
ARG GLIMMER_VERSION

FROM ${AMD64_IMAGE} AS strata-amd64
FROM ubuntu:24.04@sha256:fe81560990fae86dc4743202b2cb4d3df98d0bcf949173cecef15ce1127ef852 AS ubuntu

FROM ubuntu AS fetch-arm64
ARG CONTROL_URL CONTROL_CHECKSUM GLIMMER_URL GLIMMER_CHECKSUM GLIMMER_VERSION
ADD --checksum=${CONTROL_CHECKSUM} ${CONTROL_URL} /fetch/control.tar.gz
ADD --checksum=${GLIMMER_CHECKSUM} ${GLIMMER_URL} /fetch/glimmer.tar.gz
RUN set -e; \
    glimmer=/out/components/shapes/glimmer/engine/${GLIMMER_VERSION}-linux-aarch64-cuda-cuda13; \
    mkdir -p /out/terminal "$glimmer"; \
    tar -xzf /fetch/control.tar.gz -C /out/terminal --no-same-owner; \
    tar -xzf /fetch/glimmer.tar.gz -C "$glimmer" --no-same-owner

FROM ubuntu AS strata-arm64
ENV DEBIAN_FRONTEND=noninteractive
RUN apt-get update \
 && apt-get install -y --no-install-recommends tini ca-certificates libgomp1 libatomic1 libnuma1 zlib1g \
 && rm -rf /var/lib/apt/lists/* /var/cache/apt/*
COPY --from=fetch-arm64 /out/ /opt/strata/
ENV STRATA_COMPONENTS_DIR=/opt/strata/components \
    STRATA_INSTALL_DIR=/data/install \
    XDG_STATE_HOME=/data/state \
    XDG_CONFIG_HOME=/data/config \
    HOME=/data/home \
    PORT=8080 \
    LANG=C.UTF-8 \
    PYTHONUNBUFFERED=1 \
    PYTHONNOUSERSITE=1 \
    STRATA_IN_DOCKER=1 \
    NVIDIA_VISIBLE_DEVICES=all \
    NVIDIA_DRIVER_CAPABILITIES=compute,utility
VOLUME ["/data"]

FROM strata-${TARGETARCH}
COPY --chmod=0555 start_glimmer.py /usr/local/bin/dotcore-strata-glimmer-start
ENTRYPOINT ["/usr/bin/tini", "--"]
CMD ["dotcore-strata-glimmer-start", "--help"]
