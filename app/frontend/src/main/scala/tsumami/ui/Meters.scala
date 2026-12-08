package tsumami.ui

import org.scalajs.dom
import org.scalajs.dom.{HTMLCanvasElement, document, window}
import scala.scalajs.js
import tsumami.store.Store

/** レベルメーター. `<canvas class="meter" data-meter="キー">` に、最新の値を毎フレーム直接描く(D10) */
object Meters {
  private var started = false

  def start(): Unit = if (!started) {
    started = true
    Controls.install()
    window.requestAnimationFrame(_ => frame())
  }

  private var reported = false

  private def frame(): Unit = {
    try { draw(); Controls.sync(); NetGraph.frame() }
    catch {
      case e: Throwable if !reported =>
        reported = true
        tsumami.tauri.Tauri.fire("ui_log", js.Dynamic.literal(level = "error", msg = s"meters: $e"))
    }
    window.requestAnimationFrame(_ => frame())
  }

  private def draw(): Unit = {
    val nodes = document.querySelectorAll("canvas[data-meter]")
    for (i <- 0 until nodes.length) {
      val c = nodes(i).asInstanceOf[HTMLCanvasElement]
      val key = c.getAttribute("data-meter")
      val lv = Store.levels.selectDynamic(key)
      val (l, r) =
        if (js.isUndefined(lv)) (0.0, 0.0) else (lv.l.asInstanceOf[Double], lv.r.asInstanceOf[Double])
      paint(c, l, r)
    }
  }

  /** 0〜1 のピークを、-60dB〜0dB の目盛りで描く */
  private def pos(v: Double): Double = {
    if (v <= 0.001) 0.0 else math.max(0.0, math.min(1.0, (20 * math.log10(v) + 60) / 60))
  }

  private def paint(c: HTMLCanvasElement, l: Double, r: Double): Unit = {
    val w = c.clientWidth
    val h = c.clientHeight
    if (c.width != w) c.width = w
    if (c.height != h) c.height = h
    val g = c.getContext("2d").asInstanceOf[dom.CanvasRenderingContext2D]
    g.clearRect(0, 0, w, h)
    if (h > w) {
      // 縦のメーター(縦型のミキサー): 左右を横に並べ、下から伸ばす
      val half = w / 2.0
      for ((v, x) <- Seq((l, 0.0), (r, half))) {
        val y = pos(v) * h
        g.fillStyle = if (v > 0.89) "#ff5f57" else if (v > 0.5) "#ffb347" else "#4cd964"
        g.fillRect(x, h - y, half - 1, y)
      }
      return
    }
    val half = h / 2.0
    for ((v, y) <- Seq((l, 0.0), (r, half))) {
      val x = pos(v) * w
      g.fillStyle = if (v > 0.89) "#ff5f57" else if (v > 0.5) "#ffb347" else "#4cd964"
      g.fillRect(0, y, x, half - 1)
    }
  }
}
