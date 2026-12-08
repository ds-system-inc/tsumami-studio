package tsumami.video

import org.scalajs.dom
import org.scalajs.dom.{HTMLElement, document, window}
import scala.scalajs.js
import tsumami.tauri.Tauri

/** 映像枠の矩形を毎フレーム集め、変わったときだけ Rust に送る(docs/09-video-display.md).
  *
  * 映像枠は `data-video-source="入力元のキー"` を持つ要素. 見えている範囲は、一番近い `[data-video-clip]` の祖先
  * (なければ画面全体)で切り取る. タイルの ID は要素ごとに固定する(順番がずれると別の映像が混ざるため).
  */
object VideoLayout {
  private var last = ""
  private var started = false
  private var nextId = 1
  private val ids = js.Dynamic.newInstance(js.Dynamic.global.WeakMap)()

  private def idOf(el: HTMLElement): Int = {
    val v = ids.get(el)
    if (js.isUndefined(v)) {
      val id = nextId
      nextId += 1
      ids.set(el, id)
      id
    } else v.asInstanceOf[Int]
  }

  def start(): Unit = if (!started && Tauri.available) {
    started = true
    sendViewport()
    window.addEventListener("resize", (_: dom.Event) => sendViewport())
    window.requestAnimationFrame(_ => frame())
  }

  private def sendViewport(): Unit =
    Tauri.fire("video_set_viewport", js.Dynamic.literal(height = window.innerHeight))

  private def frame(): Unit = {
    val tiles = collect()
    val json = js.JSON.stringify(tiles)
    if (json != last) {
      last = json
      Tauri.fire("video_set_tiles", js.Dynamic.literal(tiles = tiles))
    }
    window.requestAnimationFrame(_ => frame())
  }

  private def collect(): js.Array[js.Dynamic] = {
    val out = js.Array[js.Dynamic]()
    val nodes = document.querySelectorAll("[data-video-source]")
    for (i <- 0 until nodes.length) {
      val el = nodes(i).asInstanceOf[HTMLElement]
      val r = el.getBoundingClientRect()
      val clipEl = el.closest("[data-video-clip]")
      val (l, t, rr, b) =
        if (clipEl == null) (0.0, 0.0, window.innerWidth.toDouble, window.innerHeight.toDouble)
        else {
          val c = clipEl.getBoundingClientRect()
          (c.left, c.top, c.right, c.bottom)
        }
      val cx = math.max(r.left, l)
      val cy = math.max(r.top, t)
      val cr = math.min(r.right, rr)
      val cb = math.min(r.bottom, b)
      val visible = cr > cx && cb > cy && r.width > 0 && r.height > 0
      out.push(
        js.Dynamic.literal(
          id = idOf(el),
          source = el.getAttribute("data-video-source"),
          x = r.left,
          y = r.top,
          w = r.width,
          h = r.height,
          cx = cx,
          cy = cy,
          cw = if (visible) cr - cx else 0.0,
          ch = if (visible) cb - cy else 0.0
        )
      )
    }
    out
  }
}
