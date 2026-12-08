package tsumami.ui

import org.scalajs.dom

/** 入力欄のイベント(`@change`・`@input` の event)から値を取り出す */
object Ev {
  def value(e: dom.Event): String = e.target match {
    case i: dom.HTMLInputElement    => i.value
    case s: dom.HTMLSelectElement   => s.value
    case t: dom.HTMLTextAreaElement => t.value
    case _                          => ""
  }

  def checked(e: dom.Event): Boolean = e.target match {
    case i: dom.HTMLInputElement => i.checked
    case _                       => false
  }

  /** 数(読めなければ 0) */
  def num(e: dom.Event): Double = value(e).toDoubleOption.getOrElse(0.0)

  def int(e: dom.Event): Int = value(e).toIntOption.getOrElse(0)

  /** 数の入力欄の値(空・読めないときは元の値 d のまま) */
  def intOr(e: dom.Event, d: Int): Int = value(e).trim.toIntOption.getOrElse(d)

  def numOr(e: dom.Event, d: Double): Double = value(e).trim.toDoubleOption.getOrElse(d)
}
