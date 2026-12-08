package tsumami.tauri

import scala.concurrent.{ExecutionContext, Future}
import scala.scalajs.js

/** Tauri の JS API(`window.__TAURI__`)の Scala.js ファサード.
  *
  * Rust のコマンドは JSON(js.Object)でやり取りする. 型は呼ぶ側で `js.Dynamic` か `js.Any` の派生 trait として扱う.
  */
object Tauri {
  given ExecutionContext = scala.scalajs.concurrent.JSExecutionContext.queue

  private def tauri: js.Dynamic = js.Dynamic.global.__TAURI__

  /** Tauri の中で動いているか(ブラウザで UI だけ開いたときは false) */
  def available: Boolean = js.typeOf(js.Dynamic.global.__TAURI__) != "undefined"

  /** Rust のコマンドを呼ぶ */
  def invoke[A](cmd: String, args: js.Object = js.Dynamic.literal()): Future[A] =
    if (!available) Future.failed(new IllegalStateException(s"Tauri の外では $cmd を呼べません"))
    else tauri.core.invoke(cmd, args).asInstanceOf[js.Promise[A]].toFuture

  /** 結果を使わないコマンド. 失敗はコンソールに出す(Tauri の外では何もしない) */
  def fire(cmd: String, args: js.Object = js.Dynamic.literal()): Unit =
    if (available) invoke[js.Any](cmd, args).failed.foreach { e =>
      val msg = s"$cmd: ${errorMessage(e)}"
      org.scalajs.dom.console.warn(msg)
      if (cmd != "ui_log") fire("ui_log", js.Dynamic.literal(level = "warn", msg = msg))
    }

  /** Rust から連続して値を受け取る Channel. コマンドの引数に渡す */
  def channel[A](onMessage: A => Unit): js.Dynamic = {
    val ch = js.Dynamic.newInstance(tauri.core.Channel)()
    ch.onmessage = (m: A) => onMessage(m)
    ch
  }

  /** すべてのウィンドウにイベントを送る(別ウィンドウのパネルとの受け渡し) */
  def emit(event: String, payload: js.Any): Unit =
    if (available) tauri.event.emit(event, payload)

  /** Rust から送られるイベントを受け取る. 戻り値で受け取りをやめられる */
  def listen[A](event: String)(f: A => Unit): Future[() => Unit] =
    if (!available) Future.successful(() => ())
    else
      tauri.event
        .listen(event, (e: js.Dynamic) => f(e.payload.asInstanceOf[A]))
        .asInstanceOf[js.Promise[js.Function0[Unit]]]
        .toFuture
        .map(unlisten => () => unlisten())

  /** エラーの文字列(Rust のコマンドは文字列でエラーを返す) */
  def errorMessage(e: Throwable): String = e match {
    case js.JavaScriptException(v) => v.toString
    case other                     => other.getMessage
  }
}
