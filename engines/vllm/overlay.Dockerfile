# check=skip=InvalidDefaultArgInFrom
# A pinned upstream vLLM image with one source file of an upstream pull request layered over its
# installed copy, its pins passed as build arguments from the release's pin folder. The base is a
# multi-platform index digest, so each platform builds over its own upstream image.

# The upstream image by digest; the file's name in the release's pin folder, its SHA-256 and its
# path inside the image's installed vLLM package.
ARG BASE_IMAGE
ARG FILE_NAME
ARG FILE_SHA256
ARG FILE_PATH

FROM ${BASE_IMAGE}
ARG FILE_NAME FILE_SHA256 FILE_PATH
# The build context holds only this recipe and the release's file, so the glob matches one path.
COPY --chmod=644 releases/*/${FILE_NAME} ${FILE_PATH}
RUN echo "${FILE_SHA256}  ${FILE_PATH}" | sha256sum -c -
