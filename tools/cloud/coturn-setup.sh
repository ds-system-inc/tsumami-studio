#!/bin/bash
# 試験用の coturn(apt の coturn 4.6)の設定(root で実行). 引数: <rest | lt> <公開 IP>
#   rest: REST API の共有の秘密(use-auth-secret)、lt: 長期認証(ユーザー tsumami). 秘密は /etc/coturn-test に作る(表示しない)
set -eu
mode=$1 ip=$2
install -d -m 750 -o root -g turnserver /etc/coturn-test
if [ ! -f /etc/coturn-test/secret ]; then
  umask 077
  openssl rand -hex 24 > /etc/coturn-test/secret
  openssl rand -hex 12 > /etc/coturn-test/password
fi
if [ ! -f /etc/coturn-test/cert.pem ]; then
  openssl req -x509 -newkey ec -pkeyopt ec_paramgen_curve:prime256v1 -nodes -days 365 -subj "/CN=tsumami-coturn" \
    -addext "subjectAltName=IP:$ip" -keyout /etc/coturn-test/key.pem -out /etc/coturn-test/cert.pem 2>/dev/null
  chgrp turnserver /etc/coturn-test/*.pem; chmod 640 /etc/coturn-test/key.pem /etc/coturn-test/cert.pem
fi
{
  echo "listening-port=3478"
  echo "tls-listening-port=5349"
  echo "listening-ip=$ip"
  echo "relay-ip=$ip"
  echo "min-port=49152"
  echo "max-port=60999"
  echo "realm=tsumami-net"
  echo "fingerprint"
  echo "cert=/etc/coturn-test/cert.pem"
  echo "pkey=/etc/coturn-test/key.pem"
  echo "no-cli"
  echo "no-multicast-peers"
  echo "denied-peer-ip=10.0.0.0-10.255.255.255"
  echo "denied-peer-ip=172.16.0.0-172.31.255.255"
  echo "denied-peer-ip=192.168.0.0-192.168.255.255"
  echo "log-file=/var/log/turnserver/turn.log"
  echo "simple-log"
  if [ "$mode" = rest ]; then
    echo "use-auth-secret"
    echo "static-auth-secret=$(cat /etc/coturn-test/secret)"
  else
    echo "lt-cred-mech"
    echo "user=tsumami:$(cat /etc/coturn-test/password)"
  fi
} > /etc/turnserver.conf
chmod 640 /etc/turnserver.conf; chgrp turnserver /etc/turnserver.conf
install -d -m 755 -o turnserver -g turnserver /var/log/turnserver
systemctl enable coturn >/dev/null 2>&1 || true
systemctl restart coturn
sleep 1
systemctl is-active coturn
