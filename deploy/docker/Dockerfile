# Project S dedicated server (Linux x86-64), built from the repository root:
#   docker build -f deploy/docker/Dockerfile -t project-s-server:dev .
# The content (configs + maps) is fetched at the version pinned in .content-version.

FROM rust:1.100-slim-bookworm AS chef
RUN apt-get update && apt-get install -y --no-install-recommends git ca-certificates curl xz-utils && rm -rf /var/lib/apt/lists/*
# cargo-chef (official release binary, checked by digest) splits the dependency
# build into its own layer: a change in crates/ only rebuilds the workspace.
ARG CHEF_VERSION=0.1.78
ARG CHEF_SHA256=70ef940ef90d04d122f0176fdb8d6c39069191b484a1eaa29b327370c2e1c3c0
RUN curl -fsSL --retry 5 -o /tmp/chef.txz "https://github.com/LukeMathWalker/cargo-chef/releases/download/v${CHEF_VERSION}/cargo-chef-x86_64-unknown-linux-gnu.tar.xz" \
 && echo "${CHEF_SHA256}  /tmp/chef.txz" | sha256sum -c - \
 && tar xJf /tmp/chef.txz -C /usr/local/cargo/bin --strip-components=1 cargo-chef-x86_64-unknown-linux-gnu/cargo-chef \
 && rm /tmp/chef.txz
WORKDIR /src

FROM chef AS planner
COPY . .
RUN cargo chef prepare --recipe-path recipe.json

FROM chef AS build
COPY --from=planner /src/recipe.json recipe.json
RUN cargo chef cook --locked --release -p ps-server --bin projet-s-server --recipe-path recipe.json
COPY . .
RUN git clone --quiet --depth 1 --branch "$(tr -d '[:space:]' < .content-version)" \
      https://github.com/SforSkill/Project-s-content /content \
 && cargo build --locked --release -p ps-server --bin projet-s-server \
 && strip target/release/projet-s-server

FROM debian:bookworm-slim
RUN useradd --system --uid 10001 --home-dir /opt/projet-s --shell /usr/sbin/nologin projets \
 && mkdir -p /opt/projet-s /var/lib/projet-s/replays \
 && chown projets /var/lib/projet-s/replays
WORKDIR /opt/projet-s
COPY --from=build /src/target/release/projet-s-server /opt/projet-s/projet-s-server
COPY --from=build /content/configs /opt/projet-s/configs
COPY --from=build /content/maps /opt/projet-s/maps
COPY --from=build /content/manifests /opt/projet-s/manifests
COPY deploy/server.example.toml /opt/projet-s/server.toml
USER projets
ENV PROJET_S_LOG_JSON=1 RUST_LOG=info
# 27015/udp: game. 27016/tcp: admin API (/health, /metrics; /status and /command need PROJET_S_ADMIN_TOKEN).
EXPOSE 27015/udp 27016/tcp
HEALTHCHECK --interval=15s --timeout=3s --start-period=10s \
  CMD bash -c 'exec 3<>/dev/tcp/127.0.0.1/27016 && printf "GET /health HTTP/1.0\r\n\r\n" >&3 && grep -q " 200 " <&3'
ENTRYPOINT ["/opt/projet-s/projet-s-server", "--data", "/opt/projet-s", "--config", "/opt/projet-s/server.toml", "--admin", "0.0.0.0:27016", "--replays", "/var/lib/projet-s/replays"]
