#!/bin/sh
# macOS: 指定したタイトルのウィンドウだけを撮影する(他のウィンドウは写らない)
#   tools/mac-screenshot.sh "Tsumami Studio" out.png
set -eu
TITLE=${1:-Tsumami Studio}
OUT=${2:-screenshot.png}
ID=$(swift - "$TITLE" <<'SWIFT'
import CoreGraphics
let title = CommandLine.arguments[1]
let list = CGWindowListCopyWindowInfo([.optionOnScreenOnly], kCGNullWindowID) as! [[String: Any]]
for w in list where (w[kCGWindowName as String] as? String) == title {
  print(w[kCGWindowNumber as String]!)
  break
}
SWIFT
)
[ -n "$ID" ] || { echo "ウィンドウ「$TITLE」が見つかりません"; exit 1; }
screencapture -x -o -l "$ID" "$OUT"
echo "$OUT"
