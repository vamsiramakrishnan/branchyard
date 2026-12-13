# prepare_image.py binds BASE to an inspected local copy of the operator's pin.
ARG BASE
FROM ${BASE}
USER root
RUN set -eu; \
    for cmd in sh git tar ps awk tr setsid stat tail cat date sleep id sha256sum uname python3; do \
        command -v "$cmd" >/dev/null || { echo "missing guest utility $cmd" >&2; exit 1; }; \
    done; \
    python3 -c 'import sys; assert sys.version_info >= (3, 11)'; \
    install -d -m 0755 -o 1000 -g 1000 /workspace /branchyard/home /tools
COPY guest.py /usr/local/bin/sandboxplex-agent
RUN chmod 0555 /usr/local/bin/sandboxplex-agent
ENV HOME=/branchyard/home PYTHONDONTWRITEBYTECODE=1
USER 1000:1000
WORKDIR /workspace
RUN /usr/local/bin/sandboxplex-agent --version
