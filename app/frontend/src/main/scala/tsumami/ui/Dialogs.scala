package tsumami.ui

import scala.scalajs.js
import tsumami.tauri.Tauri
import tsumami.tauri.Tauri.given

/** 追加のウィンドウ(映像チャネル・音声チャネルの追加. ボタンを押したら別ウィンドウで開き、追加できたら閉じる)と、確認のダイアログ */
object Dialogs {
  val AddVideo = "add-video"
  val AddAudio = "add-audio"
  val kinds: Map[String, String] = Map(AddVideo -> "映像チャネルを追加", AddAudio -> "音声チャネルを追加")

  def open(kind: String): Unit =
    Tauri.invoke[js.Any]("dialog_open", js.Dynamic.literal(kind = kind, title = kinds.getOrElse(kind, ""))).failed.foreach(tsumami.store.Store.error)

  /** 取り消せない操作の前に確かめる(OS のダイアログ). 「ok」を押したら f を実行する */
  def confirm(title: String, message: String, ok: String)(f: => Unit): Unit =
    Tauri.invoke[Boolean]("confirm", js.Dynamic.literal(title = title, message = message, ok = ok)).onComplete {
      case scala.util.Success(true) => f
      case scala.util.Success(_)    => ()
      case scala.util.Failure(e)    => tsumami.store.Store.error(e)
    }

  /** 追加できた: このウィンドウが追加のウィンドウなら閉じる */
  def done(): Unit = Layout.dialog.foreach(k => Tauri.fire("dialog_close", js.Dynamic.literal(kind = k)))
}
