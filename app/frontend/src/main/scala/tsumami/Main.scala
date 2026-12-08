package tsumami

import io.github.ondeoma.scalactive.components.ComponentManager.*
import org.scalajs.dom.document
import org.scalajs.dom.document.body

object Main {
  @main
  def start(): Unit = {
    // UI のエラーをアプリのログに出す(WebView の開発者ツールを開かなくても分かるように)
    if (tsumami.tauri.Tauri.available) {
      org.scalajs.dom.window.addEventListener("error", (e: org.scalajs.dom.ErrorEvent) =>
        tsumami.tauri.Tauri.fire("ui_log", scala.scalajs.js.Dynamic.literal(level = "error", msg = s"${e.message} @ ${e.filename}:${e.lineno}")))
      org.scalajs.dom.window.addEventListener("unhandledrejection", (e: org.scalajs.dom.Event) =>
        tsumami.tauri.Tauri.fire("ui_log", scala.scalajs.js.Dynamic.literal(level = "error", msg = scala.scalajs.js.JSON.stringify(e.asInstanceOf[scala.scalajs.js.Dynamic].reason))))
    }
    // 別ウィンドウ(`?win=<ID>`)は、中のパネルだけを描く(映像は主のウィンドウだけ)
    if (ui.Layout.isMain) {
      App()(body, AddMethod.appendS(IdSelector("app"))).init()
      video.VideoLayout.start()
      ui.Meters.start()
    } else if (ui.Layout.dialog.nonEmpty) {
      document.documentElement.classList.add("panel-window-root")
      DialogWindow()(body, AddMethod.appendS(IdSelector("app"))).init()
    } else {
      document.documentElement.classList.add("panel-window-root")
      PanelWindow()(body, AddMethod.appendS(IdSelector("app"))).init()
      ui.Meters.start()
    }
  }
}
