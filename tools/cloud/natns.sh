#!/bin/bash
# クラウドのサーバーの中に NAT の内側を作る(root で実行).
#   eim(10.201.1.0/24): 端点に依存しない割り当て(外のポート 33000-38999. 内側のポートをそのまま使う)
#   sym(10.201.2.0/24): 対称 NAT(外のポート 39000-44999. つなぐ先ごとに変える. fully-random)
# どちらも、内側から送った相手(IP とポート)からの返事だけを通す. 頼んでいない受信は conntrack に載る前に捨てる
# (載ると、内側から同じ相手に送るときにポートが変わり、端点に依存しない割り当てにならない)
set -eu
WAN=$(ip route show default | awk '{print $5; exit}')
sysctl -qw net.ipv4.ip_forward=1
# このサーバーの上のプログラムのポートは NAT の外のポートと重ねない
sysctl -qw net.ipv4.ip_local_port_range="45100 60999"
mk() { # 名前 番号 ポートの範囲
  local n=$1 i=$2
  if ! ip netns list | grep -qw "$n"; then
    ip netns add $n
    ip link add v-$n type veth peer name v-$n-in
    ip link set v-$n-in netns $n
    ip addr add 10.201.$i.1/24 dev v-$n; ip link set v-$n up
    ip -n $n addr add 10.201.$i.2/24 dev v-$n-in; ip -n $n link set v-$n-in up; ip -n $n link set lo up
    ip -n $n route add default via 10.201.$i.1
  fi
  ip netns exec $n sysctl -qw net.ipv4.ip_local_port_range="$3"
}
mk eim 1 "33000 38999"
mk sym 2 "39000 44999"
nft delete table ip tsnat 2>/dev/null || true
nft -f - <<NFT
table ip tsnat {
  chain post {
    type nat hook postrouting priority srcnat; policy accept;
    ip saddr 10.201.1.0/24 oifname "$WAN" meta l4proto { tcp, udp } masquerade to :33000-38999
    ip saddr 10.201.2.0/24 oifname "$WAN" meta l4proto { tcp, udp } masquerade to :39000-44999 fully-random
    ip saddr 10.201.0.0/16 oifname "$WAN" masquerade
  }
  chain in {
    type filter hook input priority filter; policy accept;
    iifname "$WAN" udp dport 33000-44999 ct state new drop
  }
}
NFT
conntrack -F >/dev/null 2>&1 || true
