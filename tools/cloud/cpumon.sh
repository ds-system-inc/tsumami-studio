#!/bin/bash
# 使い方: cpumon.sh <間隔(秒)> <名前のパターン>
# パターンに一致するアプリのプロセスごとに、アプリ本体と子プロセス(WebKit など)の CPU(1 コア = 100%)とメモリ、全体の CPU を出す
iv=${1:-5}; pat=${2:-tsumami-studio}
hz=$(getconf CLK_TCK)
desc() { local p=$1; for c in $(ps -o pid= --ppid $p); do echo $c; desc $c; done; }
ticks() { local t=0 r=0 s; for p in "$@"; do [ -r /proc/$p/stat ] || continue; s=($(sed 's/^.*) //' /proc/$p/stat)); t=$((t + s[11] + s[12])); r=$((r + $(awk '/VmRSS/{print $2}' /proc/$p/status 2>/dev/null || echo 0))); done; echo $t $r; }
declare -A prev
read -r _ a b c d e f g h _ < /proc/stat; ptot=$((a+b+c+d+e+f+g+h)); pidle=$((d+e))
while true; do
  sleep $iv
  read -r _ a b c d e f g h _ < /proc/stat; tot=$((a+b+c+d+e+f+g+h)); idle=$((d+e))
  sys=$(( 100*( (tot-ptot)-(idle-pidle) ) / (tot-ptot) )); ptot=$tot; pidle=$idle
  line="$(date +%H:%M:%S) 全体 ${sys}% load $(cut -d' ' -f1 /proc/loadavg)"
  for app in $(pgrep -f "$pat"); do
    # sudo・env などの包みは除き、アプリ本体(実行ファイルの名前が tsumami-studio で始まる)だけを数える
    exe=$(basename "$(readlink /proc/$app/exe 2>/dev/null)"); [[ "$exe" == tsumami-studio* ]] || continue
    read mt mr <<< "$(ticks $app)"; read ct cr <<< "$(ticks $(desc $app))"
    dm=$(( mt - ${prev[m$app]:-$mt} )); dc=$(( ct - ${prev[c$app]:-$ct} )); prev[m$app]=$mt; prev[c$app]=$ct
    line="$line | $app 本体 $((100*dm/hz/iv))% $((mr/1024))MB 子 $((100*dc/hz/iv))% $((cr/1024))MB"
  done
  echo "$line"
done
