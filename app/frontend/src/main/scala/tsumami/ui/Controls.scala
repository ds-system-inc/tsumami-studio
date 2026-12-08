package tsumami.ui

import org.scalajs.dom
import scala.scalajs.js

/** 縦型のミキサーのノブ(`.knob`)とフェーダー(`.fader`). 要素の data 属性で値を持ち、マウスで直接動かす(リアクティブにはしない).
  *
  *   - `data-key`(ストリップのキー)・`data-param`(設定の名前)・`data-min`・`data-max`・`data-step`・`data-default`・`data-value`
  *   - 上下にドラッグで変える(ノブは 150px で全体、フェーダーは溝の長さで全体. Shift を押すと 1/5 の細かさ)、ホイールで 1 刻み、
  *     ダブルクリックで既定の値. 変えた値は [[StripOps.set]] で Rust に送る
  *   - 見た目(ノブの角度・フェーダーのつまみの位置・値の文字)は [[Meters]] の毎フレームの描画のついでと、音声の状態が届くたび(50ms ごと)に `sync` で合わせる
  */
object Controls {
  private def num(e: dom.HTMLElement, k: String, d: Double): Double =
    e.dataset.get(k).flatMap(_.toDoubleOption).getOrElse(d)

  private def clamp(e: dom.HTMLElement, v: Double): Double = {
    val (lo, hi, step) = (num(e, "min", 0), num(e, "max", 1), num(e, "step", 0))
    val s = if (step > 0) math.round(v / step) * step else v
    math.max(lo, math.min(hi, s))
  }

  /** 0〜1 の位置 */
  private def frac(e: dom.HTMLElement): Double = {
    val (lo, hi) = (num(e, "min", 0), num(e, "max", 1))
    if (hi <= lo) 0 else (num(e, "value", lo) - lo) / (hi - lo)
  }

  private def text(e: dom.HTMLElement): String = {
    val v = num(e, "value", 0)
    e.dataset.getOrElse("param", "") match {
      case p if p.endsWith("_pan") =>
        if (math.abs(v) < 0.025) "C" else if (v < 0) f"L${-v * 100}%.0f" else f"R${v * 100}%.0f"
      case _ => if (v <= num(e, "min", -60) + 1e-9 && e.classList.contains("fader")) "-∞" else f"$v%+.1f"
    }
  }

  private def paint(e: dom.HTMLElement): Unit = {
    val f = frac(e)
    if (e.classList.contains("knob")) {
      // パンは真ん中から、ほかは左端から弧を描く
      Option(e.querySelector(".knob-dial")).foreach(_.asInstanceOf[dom.HTMLElement].style.setProperty("--a", s"${-135 + 270 * f}deg"))
    } else Option(e.querySelector(".fader-thumb")).foreach(_.asInstanceOf[dom.HTMLElement].style.bottom = s"calc(${f * 100}% - 6px)")
    Option(e.querySelector(".ctl-val")).foreach(_.textContent = text(e))
    e.dataset("shown") = e.dataset.getOrElse("value", "")
  }

  /** 描き直しが要るものだけ描く(新しく描かれた・値が変わった) */
  def sync(): Unit = {
    val nodes = dom.document.querySelectorAll(".knob[data-param], .fader[data-param]")
    for (i <- 0 until nodes.length) {
      val e = nodes(i).asInstanceOf[dom.HTMLElement]
      if (e.dataset.get("shown") != e.dataset.get("value")) paint(e)
    }
  }

  private def set(e: dom.HTMLElement, v: Double): Unit = {
    val c = clamp(e, v)
    if (e.dataset.get("value").flatMap(_.toDoubleOption).contains(c)) return
    e.dataset("value") = c.toString
    paint(e)
    for (k <- e.dataset.get("key"); p <- e.dataset.get("param")) StripOps.set(k, p, c)
  }

  private def target(ev: dom.Event): Option[dom.HTMLElement] =
    Option(ev.target.asInstanceOf[dom.Element].closest(".knob[data-param], .fader[data-param]")).map(_.asInstanceOf[dom.HTMLElement])

  private var installed = false

  def install(): Unit = if (!installed) {
    installed = true
    dom.document.addEventListener("mousedown", (ev: dom.MouseEvent) => if (ev.button == 0) target(ev).foreach { e =>
      ev.preventDefault()
      val (y0, v0) = (ev.clientY, num(e, "value", 0))
      val span = num(e, "max", 1) - num(e, "min", 0)
      val px =
        if (e.classList.contains("fader"))
          Option(e.querySelector(".fader-track")).map(_.getBoundingClientRect().height).filter(_ > 20).getOrElse(120.0)
        else 150.0
      e.classList.add("active")
      dom.document.body.classList.add("turning")
      lazy val move: js.Function1[dom.MouseEvent, Unit] = (m: dom.MouseEvent) => {
        val fine = if (m.shiftKey) 0.2 else 1.0
        set(e, v0 + (y0 - m.clientY) / px * span * fine)
      }
      lazy val up: js.Function1[dom.MouseEvent, Unit] = (_: dom.MouseEvent) => {
        dom.window.removeEventListener("mousemove", move)
        dom.window.removeEventListener("mouseup", up)
        e.classList.remove("active")
        dom.document.body.classList.remove("turning")
      }
      dom.window.addEventListener("mousemove", move)
      dom.window.addEventListener("mouseup", up)
    })
    dom.document.addEventListener("dblclick", (ev: dom.MouseEvent) => target(ev).foreach(e => set(e, num(e, "default", 0))))
    dom.document.addEventListener(
      "wheel",
      (ev: dom.WheelEvent) =>
        target(ev).foreach { e =>
          ev.preventDefault()
          val step = math.max(num(e, "step", 0.5), (num(e, "max", 1) - num(e, "min", 0)) / 100)
          set(e, num(e, "value", 0) + (if (ev.deltaY < 0) step else -step))
        },
      js.Dynamic.literal(passive = false).asInstanceOf[dom.EventListenerOptions]
    )
  }
}
