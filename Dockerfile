# an image for the model's commands, with tools for reading code. commands have no network by default, so whatever
# the model should have goes in here. for a language's own tools, start from an image that has them:
#   docker build -t loupe-rust --build-arg BASE=rust:1-slim-trixie - < Dockerfile
ARG BASE=debian:13-slim
FROM $BASE
RUN apt-get update \
    && apt-get install -y --no-install-recommends \
        binutils ca-certificates file git jq openssl patch perl python3 python3-yaml ripgrep sqlite3 tree unzip \
        universal-ctags xxd \
    && rm -rf /var/lib/apt/lists/* \
    && git config --system --add safe.directory '*'
# only /tmp is writable, and there is nothing to download from.
ENV CARGO_HOME=/tmp/.cargo CARGO_TARGET_DIR=/tmp/target CARGO_NET_OFFLINE=true GIT_OPTIONAL_LOCKS=0 PYTHONDONTWRITEBYTECODE=1
