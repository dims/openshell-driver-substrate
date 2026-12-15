# The image OpenShell's conformance tests run their sandboxes from: the
# content of OpenShell's tests/workload/Dockerfile on Ubuntu 24.04, without
# gh, which no conformance test runs, and without its USER line. The sandbox
# container of an actor starts as root, and the agent drops it to uid and gid
# 1000, which is the sandbox user here.
FROM ghcr.io/astral-sh/uv:0.12.17@sha256:10787c682e4184e4f290de1171fd4703dc63de99221f10fe1c99002ce7fa9acc AS uv
FROM ubuntu:24.04@sha256:168a88cc61bdd95c8f871e3903d4e0a525e340c2b28a70dadd6d1503ecc7c391
COPY --from=uv /uv /uvx /usr/local/bin/
# OpenShell's .python-version at the commit Cargo.toml pins.
ARG PYTHON_VERSION=3.14.5
RUN apt-get update \
    && apt-get install -y --no-install-recommends \
        bash ca-certificates curl git openssl python3 python-is-python3 \
    && rm -rf /var/lib/apt/lists/* \
    && if getent passwd ubuntu >/dev/null; then userdel ubuntu; fi \
    && if getent group ubuntu >/dev/null; then groupdel ubuntu; fi \
    && groupadd --gid 1000 sandbox \
    && useradd --uid 1000 --gid sandbox --create-home --shell /bin/bash sandbox \
    && UV_PYTHON_INSTALL_DIR=/sandbox/.uv/python uv python install "${PYTHON_VERSION}" \
    && UV_PYTHON_INSTALL_DIR=/sandbox/.uv/python uv venv --python "${PYTHON_VERSION}" /sandbox/.venv \
    && uv pip install --python /sandbox/.venv/bin/python requests==2.32.5 \
    && chown -R sandbox:sandbox /sandbox \
    && uv cache clean
ENV VIRTUAL_ENV=/sandbox/.venv
ENV PATH="/sandbox/.venv/bin:${PATH}"
WORKDIR /sandbox
