# 補助サーバー(tsumami-server)のイメージ. リポジトリのルートで作る:
#
#   docker build -f server/deploy/Dockerfile -t tsumami-server .
#
# 段は 3 つ: Rust のビルド、FFmpeg(アプリが配るものと同じ LGPL の最小構成. LL-HLS の Opus → AAC に使う)のビルド、実行.
# 設定は /etc/tsumami/server.toml(ボリュームで渡す)、録画などは /var/lib/tsumami. 仕組みは docs/11-server.md の「配備」.

ARG RUST_VERSION=1.95
ARG DEBIAN=bookworm

# ---- Rust のビルド ----
FROM rust:${RUST_VERSION}-slim-${DEBIAN} AS build
# opus(libopus を cmake で作る)・OpenH264(nasm で x86 の asm)・ring に要るもの
RUN apt-get update \
 && apt-get install -y --no-install-recommends build-essential cmake pkg-config nasm \
 && rm -rf /var/lib/apt/lists/*
WORKDIR /src
COPY . .
RUN --mount=type=cache,target=/usr/local/cargo/registry \
    --mount=type=cache,target=/src/target \
    cargo build --release --locked -p tsumami-server \
 && cp target/release/tsumami-server /usr/local/bin/tsumami-server

# ---- FFmpeg(LGPL の最小構成) ----
FROM debian:${DEBIAN} AS ffmpeg
RUN apt-get update \
 && apt-get install -y --no-install-recommends build-essential pkg-config nasm curl ca-certificates xz-utils \
 && rm -rf /var/lib/apt/lists/*
COPY tools/deps/build-ffmpeg.sh /build/build-ffmpeg.sh
# TLS(RTMPS)は要らないので gnutls なしで作る(スクリプトが注意を出す)
RUN sh /build/build-ffmpeg.sh "linux-$(uname -m)" /out \
 && mkdir -p /opt/ffmpeg \
 && cp /out/ffmpeg-*-linux-* /opt/ffmpeg/ffmpeg \
 && cp /out/ffmpeg-*-LICENSE.txt /opt/ffmpeg/LICENSE.txt \
 && cp /out/ffmpeg-*-README.txt /opt/ffmpeg/README.txt

# ---- 実行 ----
FROM debian:${DEBIAN}-slim
RUN apt-get update \
 && apt-get install -y --no-install-recommends ca-certificates \
 && rm -rf /var/lib/apt/lists/* \
 && groupadd --system --gid 10001 tsumami \
 && useradd --system --uid 10001 --gid tsumami --home-dir /var/lib/tsumami --shell /usr/sbin/nologin tsumami \
 && mkdir -p /etc/tsumami /var/lib/tsumami/recordings \
 && chown -R tsumami:tsumami /var/lib/tsumami
COPY --from=build /usr/local/bin/tsumami-server /usr/local/bin/tsumami-server
COPY --from=ffmpeg /opt/ffmpeg /usr/local/lib/tsumami/ffmpeg
# FFmpeg の場所(crates/deps の探し方の最初)
ENV TSUMAMI_FFMPEG=/usr/local/lib/tsumami/ffmpeg/ffmpeg
USER tsumami
WORKDIR /var/lib/tsumami
VOLUME ["/var/lib/tsumami"]
# HTTP(S)・WebRTC のメディア・STUN/TURN・TURN の TLS・RTMP. TURN の relay の範囲は設定の port_min〜port_max(UDP)
EXPOSE 7700/tcp 7701/udp 3478/udp 3478/tcp 5349/tcp 1935/tcp
# HTTP で待ち受けるとき(TLS はリバースプロキシで終端する)の確認. HTTPS で待ち受けるなら compose で上書きする
HEALTHCHECK --interval=30s --timeout=6s --start-period=10s CMD ["tsumami-server", "--health"]
ENTRYPOINT ["tsumami-server"]
CMD ["--config", "/etc/tsumami/server.toml"]
