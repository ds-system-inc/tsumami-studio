package tsumami.ui

import org.scalajs.dom

/** 一覧(チャット・コメント)の自動スクロール */
object Scroll {

  /** update で行を足したあと、一番下を見ていたなら下まで送る(上にさかのぼって読んでいる間は動かさない) */
  def follow(selector: String)(update: => Unit): Unit = {
    def log = Option(dom.document.querySelector(selector))
    val atEnd = log.forall(e => e.scrollHeight - e.scrollTop - e.clientHeight < 40)
    update
    if (atEnd) dom.window.setTimeout(() => log.foreach(e => e.scrollTop = e.scrollHeight), 0)
  }
}
