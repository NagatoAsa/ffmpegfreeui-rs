# 多阶段镜像：Rust 构建（WASM 前端 + Web 服务端）→ Debian slim 运行时。
#
# 运行时镜像明确不包含 ffmpeg/ffprobe/ffplay、Node.js、X11/wgpu 或 Xvfb：
# 用户把宿主机 FFmpeg 目录挂载到容器内（如 /opt/ffmpeg:ro），再在 Web 的
# 「FFmpeg 版本管理」里添加该容器内路径、扫描并分配功能：WebUI 显示 7 项（不含调试播放器）；服务端/内部枚举仍保留 8 项（旧 debug_player 分配不显示）。
#
# 基础镜像与 crates.io 的实际来源完全由构建方的 Docker/Podman 网络/代理配置决定；
# 本文件不写任何 registry/mirror/代理地址或凭据，也不复制/依赖本地 Cargo 源配置
# 或内部缓存目录（公开仓库不含本地构建缓存）。依赖从标准 crates.io 解析，由
# Cargo.lock 锁定。需要改用带 registry 前缀的基础镜像名时，可通过
# --build-arg RUST_IMAGE=... / RUNTIME_IMAGE=... 注入（例如由构建环境提供）。

ARG RUST_IMAGE=rust:1.99-trixie
ARG RUNTIME_IMAGE=debian:trixie-slim

# ---------------------------------------------------------------------------
# 构建阶段：安装 wasm32 目标与固定版本 wasm-bindgen，构建前端产物与 Web 服务端
# ---------------------------------------------------------------------------
FROM ${RUST_IMAGE} AS rust-builder

# 固定 wasm-bindgen 0.2.130（与 scripts/build-webui-wasm.sh 的 EXPECTED_BINDGEN_VERSION 一致）。
ARG WASM_BINDGEN_VERSION=0.2.130
# 官方发布包的 SHA-256（固定版本、按构建架构选择；校验失败即构建失败）。
ARG WASM_BINDGEN_SHA256_X86_64=9687f3bb551b9f66f37ed32a40d7913a00f7962db653054e56857bc306c3227f
ARG WASM_BINDGEN_SHA256_AARCH64=99ffc93ce80081b91632e2b539b782821a8f3439ab0fddc645287462b2f55d3d

WORKDIR /src

# 预编译 wasm-bindgen CLI（官方发布包，不依赖 Node/npm/cargo install）；按 dpkg 架构选择
# x86_64/aarch64，校验 SHA-256 与 --version。构建阶段需要网络访问 GitHub Releases。
RUN set -eu; \
    rustup target add wasm32-unknown-unknown; \
    case "$(dpkg --print-architecture)" in \
      amd64) bindgen_triple="x86_64-unknown-linux-musl"; bindgen_sha="${WASM_BINDGEN_SHA256_X86_64}" ;; \
      arm64) bindgen_triple="aarch64-unknown-linux-musl"; bindgen_sha="${WASM_BINDGEN_SHA256_AARCH64}" ;; \
      *) echo "unsupported build architecture: $(dpkg --print-architecture)" >&2; exit 1 ;; \
    esac; \
    asset="wasm-bindgen-${WASM_BINDGEN_VERSION}-${bindgen_triple}.tar.gz"; \
    curl -fsSL --retry 5 --retry-delay 2 -o "/tmp/${asset}" \
      "https://github.com/wasm-bindgen/wasm-bindgen/releases/download/${WASM_BINDGEN_VERSION}/${asset}"; \
    printf '%s  %s\n' "${bindgen_sha}" "/tmp/${asset}" | sha256sum -c -; \
    tar -xzf "/tmp/${asset}" -C /tmp; \
    install -m 0755 "/tmp/wasm-bindgen-${WASM_BINDGEN_VERSION}-${bindgen_triple}/wasm-bindgen" /usr/local/bin/wasm-bindgen; \
    rm -rf "/tmp/${asset}" "/tmp/wasm-bindgen-${WASM_BINDGEN_VERSION}-${bindgen_triple}"; \
    test "$(wasm-bindgen --version | awk '{print $2}')" = "${WASM_BINDGEN_VERSION}"

# 仅复制公开构建所需内容（.dockerignore 排除 target/web/docs/证据/Node 依赖，
# 以及任何本地 Cargo 源配置/内部缓存）；不复制本地依赖源配置，公开构建走标准
# crates.io 与 GitHub Releases。
COPY Cargo.toml Cargo.lock ./
COPY crates ./crates
COPY assets ./assets
COPY scripts/build-webui-wasm.sh ./scripts/build-webui-wasm.sh

# 1) WASM 前端生产构建（含 .gz 预压缩，输出 index.html + 内容哈希 assets）。
RUN chmod 0755 scripts/build-webui-wasm.sh \
    && scripts/build-webui-wasm.sh --dist /out/web

# 2) Web 服务端（纯服务端 crate，不依赖 eframe/wgpu/X11/Node/ffmpeg）。
RUN cargo build --release --locked -p ffmpegfreeui-rs-web \
    && install -m 0755 target/release/ffmpegfreeui-rs-web /out/ffmpegfreeui-rs-web

# ---------------------------------------------------------------------------
# 运行时阶段：仅 ca-certificates + tini + util-linux（setpriv 等）+ 应用文件
# ---------------------------------------------------------------------------
FROM ${RUNTIME_IMAGE} AS runtime

# 不安装 ffmpeg/ffprobe/ffplay、Node.js、X11/wgpu 或任何桌面运行时。
# tini 是唯一 init；入口降权使用 util-linux 的 setpriv。
RUN set -eu; \
    apt-get update; \
    apt-get install -y --no-install-recommends ca-certificates tini util-linux; \
    rm -rf /var/lib/apt/lists/*; \
    groupadd --gid 1000 ffmpegfreeui; \
    useradd --uid 1000 --gid 1000 --no-create-home --home-dir /nonexistent --shell /usr/sbin/nologin ffmpegfreeui; \
    install -d -o 1000 -g 1000 -m 0755 /data; \
    install -d -o 0 -g 0 -m 0755 /app/web

COPY --from=rust-builder /out/ffmpegfreeui-rs-web /usr/local/bin/ffmpegfreeui-rs-web
COPY --from=rust-builder /out/web /app/web
COPY docker/entrypoint.sh /usr/local/bin/docker-entrypoint.sh
RUN chmod 0755 /usr/local/bin/docker-entrypoint.sh /usr/local/bin/ffmpegfreeui-rs-web

# 静态前端目录（--static-dir 仍由 CMD 显式传入，二者一致）。
ENV FFMPEGFREEUI_RS_WEB_STATIC_DIR=/app/web
EXPOSE 8080

# 默认非 root 运行；/data 必须由宿主卷提供可写权限（compose.yaml 默认 user: "1000:1000"；按宿主 UID/GID 调整）。
USER 1000:1000

# 健康检查直接执行二进制（不经过入口，不依赖 /data 可写）；200 → 退出码 0。
HEALTHCHECK --interval=30s --timeout=5s --start-period=10s --retries=3 \
  CMD ["/usr/local/bin/ffmpegfreeui-rs-web", "--health-check", "http://127.0.0.1:8080/healthz"]

# tini 转发信号并回收僵尸；入口在非 root 下校验 /data 可写后 exec 服务，
# 仅在显式 root 启动时按 PUID/PGID chown /data 并 setpriv 降权。
ENTRYPOINT ["/usr/bin/tini", "--", "/usr/local/bin/docker-entrypoint.sh"]
CMD ["/usr/local/bin/ffmpegfreeui-rs-web", "--bind", "0.0.0.0:8080", "--data-dir", "/data", "--static-dir", "/app/web"]
