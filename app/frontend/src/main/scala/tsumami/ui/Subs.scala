package tsumami.ui

import org.scalajs.dom
import scala.scalajs.js
import tsumami.tauri.Tauri
import tsumami.tauri.Tauri.given

/** コンポーネントが `mounted` で始めた定期の読み込み・Rust のイベントの受け取り・DOM のイベント. `unmounted` で [[close]] すると、すべて止める.
  *
  * パネルは隠す・出すたびに作り直されるので、止め忘れると受け取りが重なる(同じ知らせが何度も出る・古い状態で動く).
  */
final class Subs {
  private var offs: List[() => Unit] = Nil
  private var closed = false

  private def add(off: () => Unit): Unit = if (closed) off() else offs ::= off

  /** ms ごとに f を呼ぶ. panel(パネルの ID)を渡すと、そのパネルが画面に出ている間だけ呼ぶ. ウィンドウが隠れている間はどれも呼ばない */
  def every(ms: Int, panel: String = "")(f: => Unit): Unit = {
    val id = dom.window.setInterval(() => if (Subs.visible(panel)) f, ms)
    add(() => dom.window.clearInterval(id))
  }

  /** Rust・ほかのウィンドウからのイベントを受け取る */
  def listen[A](event: String)(f: A => Unit): Unit = Tauri.listen[A](event)(f).foreach(add)

  /** window などの DOM のイベントを受け取る. capture なら、ほかの受け取りより先に受け取る(止めることもできる) */
  def on[E <: dom.Event](target: dom.EventTarget, event: String, capture: Boolean = false)(f: E => Unit): Unit = {
    val fn: js.Function1[E, Unit] = f
    target.addEventListener(event, fn, capture)
    add(() => target.removeEventListener(event, fn, capture))
  }

  def close(): Unit = {
    closed = true
    offs.foreach(_())
    offs = Nil
  }
}

object Subs {
  /** ウィンドウが見えていて、パネル(`PanelBox` の `data-panel`)が画面に出ているか. 列を閉じたときは display: none になる.
    * 最小化したパネル(見出しだけ)も、中身を読まなくてよいので出ていない扱いにする */
  def visible(panel: String): Boolean =
    !dom.document.hidden && (panel.isEmpty || {
      val e = dom.document.querySelector(s"""[data-panel="$panel"]""")
      e != null && e.getClientRects().length > 0 && !e.classList.contains("collapsed")
    })
}
