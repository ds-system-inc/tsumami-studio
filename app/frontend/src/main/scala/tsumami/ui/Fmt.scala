package tsumami.ui

import scala.scalajs.js

/** 表示の整形(ビットレート・時間・大きさ)と、状態の色のクラス. Rust から届いた JSON の値の取り出しも置く */
object Fmt {
  /** ビットレート(1000 kbps 以上は Mbps) */
  def rate(kbps: Double): String = if (kbps >= 1000) f"${kbps / 1000}%.1f Mbps" else f"$kbps%.0f kbps"

  /** 時間(1 秒以上は秒) */
  def ms(v: Double): String = if (v >= 1000) f"${v / 1000}%.1f 秒" else f"$v%.0f ms"

  /** ファイルの大きさ */
  def bytes(b: Double): String =
    if (b >= 1e9) f"${b / 1e9}%.2f GB" else if (b >= 1e6) f"${b / 1e6}%.1f MB" else f"${b / 1e3}%.0f KB"

  /** 経過時間を 分:秒 で(収録の経過・マーカーの位置) */
  def clock(sec: Double): String = {
    val t = sec.toInt.max(0)
    f"${t / 60}%02d:${t % 60}%02d"
  }

  /** 残り時間などを 時間・分・秒 で */
  def duration(sec: Double): String = {
    val t = sec.ceil.toInt.max(0)
    if (t >= 3600) f"${t / 3600}時間${t % 3600 / 60}%02d分" else if (t >= 60) f"${t / 60}分${t % 60}%02d秒" else s"${t}秒"
  }

  /** 状態の色のクラス(`lv-ok`・`lv-info`・`lv-warn`・`lv-bad`). 回線品質の good も ok として扱う */
  def level(v: String): String = v match {
    case "ok" | "good"   => "lv-ok"
    case "info"          => "lv-info"
    case "warn"          => "lv-warn"
    case _               => "lv-bad"
  }

  // ---- Rust から届いた JSON(js.Dynamic)の値. 無い・型が違うときは空 ----

  def has(v: js.Any): Boolean = v != null && !js.isUndefined(v)

  def str(v: js.Any): String = if (js.typeOf(v) == "string") v.asInstanceOf[String] else ""

  def num(v: js.Any): Option[Double] = if (js.typeOf(v) == "number") Some(v.asInstanceOf[Double]) else None

  def bool(v: js.Any): Boolean = js.typeOf(v) == "boolean" && v.asInstanceOf[Boolean]

  def arr(v: js.Any): List[js.Dynamic] = if (js.Array.isArray(v)) v.asInstanceOf[js.Array[js.Dynamic]].toList else Nil
}
