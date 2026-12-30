# Hermes Agent v1.1.2, pinned to its immutable multi-platform index.
# Review the release and run `just apps::hermes::image-test` on each native platform.
FROM nousresearch/hermes-agent@sha256:9f8dd7b15c93167a77a9fc0b72eca822d1ff35c322f5cdd0381c3bb18ca3d312

# Preserve the upstream entrypoint so its volume preparation, gateway
# supervision, and non-root execution remain in effect. The catalog arguments invoke
# this wrapper, which owns only /opt/data/config.yaml before launching Hermes.
COPY --chmod=0555 start.sh /usr/local/bin/dotcore-hermes-start

ENV HERMES_GATEWAY_BOOTSTRAP_STATE=running
