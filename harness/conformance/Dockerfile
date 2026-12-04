# The image OpenShell's conformance tests run their sandboxes from: the
# content of OpenShell's e2e/workload/Dockerfile on Ubuntu 24.04, made a
# sandbox image of this driver as runtime/README.md asks. The sandbox user has
# uid and gid 65532, the identity every bundle names; upstream gives it 1000.
ARG RUNTIME_IMAGE
FROM ghcr.io/astral-sh/uv:0.12.17@sha256:10787c682e4184e4f290de1171fd4703dc63de99221f10fe1c99002ce7fa9acc AS uv
FROM ${RUNTIME_IMAGE} AS runtime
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
    && groupadd --gid 65532 sandbox \
    && useradd --uid 65532 --gid sandbox --create-home --shell /bin/bash sandbox \
    && UV_PYTHON_INSTALL_DIR=/sandbox/.uv/python uv python install "${PYTHON_VERSION}" \
    && UV_PYTHON_INSTALL_DIR=/sandbox/.uv/python uv venv --python "${PYTHON_VERSION}" /sandbox/.venv \
    && uv pip install --python /sandbox/.venv/bin/python requests==2.32.5 \
    && chown -R sandbox:sandbox /sandbox \
    && uv cache clean
COPY --from=runtime /openshell-sandbox /openshell-sandbox
COPY --from=runtime /openshell-supervisor /openshell-supervisor
COPY --from=runtime /opt/openshell-substrate/launcher.py /opt/openshell-substrate/launcher.py
# As runtime/Dockerfile: the channel directory and /etc belong to the sandbox
# user, and no setuid binary stays.
RUN install -d -o 65532 -g 65532 -m 700 /.openshell /.openshell/channel /.openshell/channel/sandbox \
    && chown 65532:65532 /etc && find / -xdev -perm /6000 -type f -exec chmod a-s {} +
ENV VIRTUAL_ENV=/sandbox/.venv
ENV PATH="/sandbox/.venv/bin:${PATH}"
WORKDIR /sandbox
USER 65532:65532
ENTRYPOINT ["python3", "/opt/openshell-substrate/launcher.py", "sandbox"]
