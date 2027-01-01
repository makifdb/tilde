# Reproducible Linux runner for bench/compare_agents.py.
#
# Builds tilde from this checkout and installs every benchmark agent into
# /opt/agent-bench, so a run is self-contained: no host config, no host HOME,
# no host daemons. Numbers from this image are Linux numbers and are not
# comparable with the macOS table (tilde's macOS keychain cost does not exist
# here).
#
# Usage (from the repo root):
#   docker build -f bench/Dockerfile -t tilde-bench .
#   docker run --rm tilde-bench                       # full run, prints a table
#   docker run --rm tilde-bench --runs 10 --only typ0,fx
#   docker run --rm -v "$PWD/bench:/out" tilde-bench --out /out/report.json
FROM rust:1.101-bookworm AS tilde

WORKDIR /src
COPY Cargo.toml Cargo.lock ./
COPY crates ./crates
RUN cargo build --release --locked -p tilde


FROM node:22-bookworm-slim

ARG DEBIAN_FRONTEND=noninteractive
RUN apt-get update \
 && apt-get install -y --no-install-recommends \
      ca-certificates curl git python3 tmux procps xz-utils \
 && rm -rf /var/lib/apt/lists/*

# omp's CLI is bun-only syntax, so the agent install needs bun on PATH.
RUN npm install -g bun@1.5.0 --silent

# Keep the host and the image layout identical to the local harness.
ENV AGENT_BENCH_DIR=/opt/agent-bench \
    TILDE_BIN=/usr/local/bin/tilde \
    PATH=/opt/agent-bench/npm/node_modules/.bin:/opt/agent-bench/omp/node_modules/.bin:/opt/agent-bench/bin:$PATH

WORKDIR /src
COPY bench ./bench
COPY --from=tilde /src/target/release/tilde /usr/local/bin/tilde

RUN chmod +x bench/setup_agents.sh \
 && bench/setup_agents.sh \
 && test -x /usr/local/bin/tilde

# A run needs a writable TMPDIR; the harness creates its own isolated HOME
# under it and the HOME guard stays active.
ENV TMPDIR=/tmp

# BENCH_TOOL_CALL=1 switches the mock to a tool-call turn; BENCH_SANDBOX has no
# effect on Linux (seatbelt is macOS-only).
ENTRYPOINT ["python3", "bench/compare_agents.py"]
CMD ["--runs", "10", "--rss-runs", "2", "--cpu-window", "10"]
