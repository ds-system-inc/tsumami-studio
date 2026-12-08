package tsumami.ui

import org.scalajs.dom
import org.scalajs.dom.HTMLInputElement
import scala.scalajs.js
import tsumami.store.*
import tsumami.tauri.Tauri

/** ミキサーのストリップ(横型の [[Strip]]・縦型の ConsoleStrip)で共通の操作: 設定を書き換えて Rust に送る、エフェクトの一覧 */
object StripOps {
  def update(row: StripRow)(f: js.Dynamic => Unit): Unit = {
    f(row.settings)
    Tauri.fire("audio_settings", js.Dynamic.literal(key = row.key, settings = row.settings))
  }

  /** キーで探して 1 つの値を書き換える(ノブ・フェーダー) */
  def set(key: String, param: String, v: js.Any): Unit =
    Store.strips.v.find(_.key == key).foreach(r => update(r)(_.updateDynamic(param)(v)))


  def get(row: StripRow, name: String): String = row.settings.selectDynamic(name).toString
  def on(row: StripRow, name: String): Boolean = row.settings.selectDynamic(name).asInstanceOf[Boolean]

  def remove(row: StripRow): Unit =
    row.key.stripPrefix("local:").toIntOption.foreach(id =>
      Dialogs.confirm("チャネルの削除", s"「${row.label}」の音声チャネルを削除します.", "削除")(Tauri.fire("audio_remove", js.Dynamic.literal(id = id)))
    )

  def delay(row: StripRow): String = row.delayMs.map(v => f"受信の待ち $v%.0f ms").getOrElse("")

  // エフェクトの種類と、調整できるパラメーター(名前, 表示, 最小, 最大, 刻み, 初期値)
  val kinds: List[(String, String, List[(String, String, Double, Double, Double, Double)])] = List(
    ("denoise", "ノイズ抑制", Nil),
    ("gate", "ゲート", List(("threshold_db", "しきい値", -80, 0, 1, -50))),
    ("eq", "EQ", List(("low_db", "低域", -15, 15, 0.5, 0), ("mid_db", "中域", -15, 15, 0.5, 0), ("mid_hz", "中域 Hz", 200, 8000, 10, 1000), ("high_db", "高域", -15, 15, 0.5, 0))),
    ("compressor", "コンプ", List(("threshold_db", "しきい値", -60, 0, 1, -20), ("ratio", "比率", 1, 20, 0.5, 3), ("attack_ms", "アタック", 1, 100, 1, 10), ("release_ms", "リリース", 20, 1000, 10, 150), ("makeup_db", "メイクアップ", 0, 24, 0.5, 3))),
    ("limiter", "リミッター", List(("ceiling_db", "上限", -20, 0, 0.5, -1))),
    ("reverb", "リバーブ", List(("mix", "量", 0, 1, 0.01, 0.2), ("room", "広さ", 0, 1, 0.01, 0.5)))
  )

  def fx(row: StripRow): js.Array[js.Dynamic] = row.settings.effects.asInstanceOf[js.Array[js.Dynamic]]

  def fxList(row: StripRow): List[js.Dynamic] = fx(row).toList

  def kindOf(e: js.Dynamic): (String, String, List[(String, String, Double, Double, Double, Double)]) =
    kinds.find(_._1 == e.selectDynamic("type").asInstanceOf[String]).getOrElse(kinds.head)

  def addFx(row: StripRow, e: dom.Event): Unit = {
    val sel = e.target.asInstanceOf[dom.HTMLSelectElement]
    kinds.find(_._1 == sel.value).foreach { case (t, _, params) =>
      val o = js.Dynamic.literal(`type` = t)
      params.foreach(p => o.updateDynamic(p._1)(p._6))
      update(row)(_ => fx(row).push(o))
      Store.fxTick := Store.fxTick.v + 1
    }
    sel.value = ""
  }

  def removeFx(row: StripRow, i: Int): Unit = {
    update(row)(_ => fx(row).splice(i, 1))
    Store.fxTick := Store.fxTick.v + 1
  }

  def setParam(row: StripRow, e: js.Dynamic, name: String, ev: dom.Event): Unit =
    update(row)(_ => e.updateDynamic(name)(Ev.num(ev)))
}
