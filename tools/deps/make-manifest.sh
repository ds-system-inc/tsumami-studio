#!/bin/sh
# 配布物のフォルダのマニフェスト(deps-manifest.json)を作り、Ed25519 で署名する(deps-manifest.json.sig). D12.
#
#   tools/deps/make-manifest.sh [配布物のフォルダ] [秘密鍵のファイル]
#
# 既定は tools/deps/local/dist と、TSUMAMI_DEPS_KEY か tools/deps/local/release.key(git の管理外).
# 秘密鍵はリポジトリの外(パスワードマネージャーなど)で保管し、署名するときだけ置くのがよい.
# 署名したら、アプリに埋め込んだ公開鍵(crates/deps/src/lib.rs の PUBLIC_KEY)で確かめる.
# 開発用の鍵で署名したときは、公開鍵を TSUMAMI_DEPS_PUBKEY に入れて開発ビルドのアプリを起動する.
set -eu
ROOT=$(cd "$(dirname "$0")/../.." && pwd)
DIST=${1:-$ROOT/tools/deps/local/dist}
KEY=${2:-${TSUMAMI_DEPS_KEY:-$ROOT/tools/deps/local/release.key}}
cd "$ROOT"
cargo build -q -p tsumami-deps --bin tsumami-deps
./target/debug/tsumami-deps manifest "$DIST" "$KEY"
./target/debug/tsumami-deps verify "$DIST" "$(./target/debug/tsumami-deps pubkey "$KEY")"
if [ "$(./target/debug/tsumami-deps pubkey "$KEY")" != "$(sed -n 's/^pub const PUBLIC_KEY: &str = "\(.*\)";/\1/p' crates/deps/src/lib.rs)" ]; then
  echo "注意: アプリに埋め込んだ公開鍵とは別の鍵です(開発用の鍵なら TSUMAMI_DEPS_PUBKEY を設定して試す)"
fi
