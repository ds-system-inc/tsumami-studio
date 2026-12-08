<script lang="scala">
import scala.scalajs.js
import org.scalajs.dom
import tsumami.tauri.Tauri
import Tauri.given

// 配信の映像の上の操作用の層(ProgramEdit). 映像枠(.video-tile)の中に置く
case class State(subs: Subs = Subs(), var edit: Option[ProgramEdit] = None)

def initState() = State()

def mounted(s: State): Unit = {
  val layer = dom.document.querySelector(".pe-layer").asInstanceOf[dom.HTMLElement]
  if (layer != null) {
    val ed = ProgramEdit(layer)
    s.edit = Some(ed)
    s.subs.on[dom.MouseEvent](layer, "mousedown")(ed.down)
    s.subs.on[dom.MouseEvent](layer, "dblclick")(_ => ed.reset())
    s.subs.on[dom.MouseEvent](dom.window, "mousemove")(ed.moveTo)
    s.subs.on[dom.MouseEvent](dom.window, "mouseup")(_ => ed.up())
    // 選んでいる間は、矢印キーで動かす(入力中・ほかのショートカットより先に受け取る)
    s.subs.on[dom.KeyboardEvent](dom.window, "keydown", capture = true) { e =>
      if (ed.selected && !Shortcuts.typing(e) && !e.ctrlKey && !e.metaKey && !e.altKey) ed.key(e)
    }
    // 描いた位置(合成の画素)を読む
    def load(): Unit = Tauri.invoke[js.Dynamic]("broadcast_layout").foreach(v => ed.setView(ProgramEdit.view(v)))
    load()
    s.subs.every(300)(load())
  }
}

def unmounted(s: State): Unit = s.subs.close()
</script>

<template>
  <div class="pe-layer" title="クリックで選び、ドラッグで動かす. 角で大きさ・辺で伸ばす・Alt で切り抜き・上の丸で回す. ダブルクリックで元に戻す"></div>
</template>
