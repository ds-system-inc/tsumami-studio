#!/bin/sh
# certbot が証明書を更新したときに、tsumami-server が読める場所に写して読み直させる.
# (Let's Encrypt の秘密鍵は root だけが読める. TURN の TLS・サーバー自身の HTTPS に使う)
#
#   sudo install -m 755 certbot-deploy-hook.sh /etc/letsencrypt/renewal-hooks/deploy/tsumami-server.sh
#   sudo DOMAIN=live.example.com /etc/letsencrypt/renewal-hooks/deploy/tsumami-server.sh   # 初回
#
# certbot から呼ばれるときは RENEWED_LINEAGE(/etc/letsencrypt/live/<ドメイン>)が入っている.
set -eu
SRC=${RENEWED_LINEAGE:-/etc/letsencrypt/live/${DOMAIN:?DOMAIN か RENEWED_LINEAGE が要ります}}
DEST=/etc/tsumami/tls
install -d -m 750 -o root -g tsumami "$DEST"
install -m 644 -o root -g tsumami "$SRC/fullchain.pem" "$DEST/fullchain.pem.new"
install -m 640 -o root -g tsumami "$SRC/privkey.pem" "$DEST/privkey.pem.new"
mv "$DEST/fullchain.pem.new" "$DEST/fullchain.pem"
mv "$DEST/privkey.pem.new" "$DEST/privkey.pem"
# 動いていれば読み直す(SIGHUP)
systemctl reload tsumami-server 2>/dev/null || true
