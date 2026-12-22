# check=skip=InvalidDefaultArgInFrom
# One Strata release on CUDA 13, its pins passed as build arguments from the release's pin folder. A
# stage per platform, ending in `FROM strata-${TARGETARCH}`: BuildKit builds only the stages of the
# platform it targets. Update both platforms together, with the wrapper check in AGENTS.md.

# The release's upstream image (its `-cuda13` tag) by digest, and its linux-aarch64 packages: each
# package's URL and checksum as the release's signed feed lists them, and the engine versions they
# install.
ARG AMD64_IMAGE
ARG CONTROL_URL
ARG CONTROL_CHECKSUM
ARG ENGINE_URL
ARG ENGINE_CHECKSUM
ARG ENGINE_VERSION
ARG INKLING_URL
ARG INKLING_CHECKSUM
ARG INKLING_VERSION
ARG ARM64_PACKAGES=base

# linux/amd64: upstream's published image.
FROM ${AMD64_IMAGE} AS strata-amd64

# linux/arm64: upstream's release packages, laid out as upstream's image does. The engine needs
# glibc 2.38 or newer.
FROM ubuntu:24.04@sha256:fe81560990fae86dc4743202b2cb4d3df98d0bcf949173cecef15ce1127ef852 AS ubuntu

FROM ubuntu AS fetch-arm64-base
ARG CONTROL_URL CONTROL_CHECKSUM ENGINE_URL ENGINE_CHECKSUM ENGINE_VERSION INKLING_URL INKLING_CHECKSUM INKLING_VERSION
ADD --checksum=${CONTROL_CHECKSUM} ${CONTROL_URL} /fetch/control.tar.gz
ADD --checksum=${ENGINE_CHECKSUM} ${ENGINE_URL} /fetch/engine.tar.gz
ADD --checksum=${INKLING_CHECKSUM} ${INKLING_URL} /fetch/inkling.tar.gz
RUN set -e; \
    engine=/out/components/engine/${ENGINE_VERSION}-linux-aarch64-cuda-cuda13; \
    inkling=/out/components/shapes/inkling2/engine/${INKLING_VERSION}-linux-aarch64-cuda-cuda13; \
    mkdir -p /out/terminal "$engine" "$inkling"; \
    tar -xzf /fetch/control.tar.gz -C /out/terminal --no-same-owner; \
    tar -xzf /fetch/engine.tar.gz -C "$engine" --no-same-owner; \
    tar -xzf /fetch/inkling.tar.gz -C "$inkling" --no-same-owner

# Releases without extra shape packages never reach their download stage.
FROM fetch-arm64-base AS fetch-arm64-extended
ARG NEMOCHONK_URL NEMOCHONK_CHECKSUM NEMOCHONK_VERSION GLIMMER_URL GLIMMER_CHECKSUM GLIMMER_VERSION
ADD --checksum=${NEMOCHONK_CHECKSUM} ${NEMOCHONK_URL} /fetch/nemochonk.tar.gz
ADD --checksum=${GLIMMER_CHECKSUM} ${GLIMMER_URL} /fetch/glimmer.tar.gz
RUN set -e; \
    nemochonk=/out/components/shapes/nemochonk/engine/${NEMOCHONK_VERSION}-linux-aarch64-cuda-cuda13; \
    glimmer=/out/components/shapes/glimmer/engine/${GLIMMER_VERSION}-linux-aarch64-cuda-cuda13; \
    mkdir -p "$nemochonk" "$glimmer"; \
    tar -xzf /fetch/nemochonk.tar.gz -C "$nemochonk" --no-same-owner; \
    tar -xzf /fetch/glimmer.tar.gz -C "$glimmer" --no-same-owner

FROM fetch-arm64-${ARM64_PACKAGES} AS fetch-arm64

FROM ubuntu AS strata-arm64
ENV DEBIAN_FRONTEND=noninteractive
RUN apt-get update \
 && apt-get install -y --no-install-recommends tini ca-certificates libgomp1 libatomic1 libnuma1 zlib1g \
 && rm -rf /var/lib/apt/lists/* /var/cache/apt/*
COPY --from=fetch-arm64 /out/ /opt/strata/
# Upstream's image environment: the server finds the engine package and keeps its state under /data.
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

# Upstream's entrypoint always turns an API key on. Dotcore runs its own keyless wrapper as the
# command instead, under the image's init.
COPY --chmod=0555 start.py /usr/local/bin/dotcore-strata-start

ENTRYPOINT ["/usr/bin/tini", "--"]
CMD ["dotcore-strata-start", "--help"]
