package tsumami.ui

import io.github.ondeoma.scalactive.components.ComponentManager.*
import org.scalajs.dom
import scala.scalajs.js
import tsumami.store.Store
import tsumami.tauri.Tauri
import tsumami.tauri.Tauri.given

/** キーボードショートカット. キーは `Ctrl+Alt+Shift+Meta+キー` の形の文字列(キーは物理的な位置: `M`、`1`、`F1`、`[` など) */
object Shortcuts {
  case class Action(id: String, label: String, default: String)

  private val isMac = dom.window.navigator.platform.startsWith("Mac")

  /** 文字の入力中は、修飾キーが付いていても動かさない操作(押し間違えると配信に出るもの) */
  private val notWhileTyping = Set("take")

  val actions: List[Action] = List(
    Action("mute", "マイクのミュート(送信停止)の切り替え", "M"),
    Action("talkback", "トークバック(配信に乗らない打ち合わせの声)の切り替え", "Alt+T"),
    Action("talkback_hold", "トークバック(キーを押している間)", "T"),
    Action("record", "収録の開始・停止(全員)", "Alt+R"),
    Action("mark", "収録のマーカーを付ける(全員の収録に入る)", "Alt+K"),
    Action("broadcast", "配信の開始・停止(有効な送り先すべて)", "Alt+B"),
    Action("preview", "配信のプレビューの開始・停止", "Alt+P"),
    Action("take", "次のシーンを本番に出す(次のシーン方式の切り替え)", if (isMac) "Meta+Shift+Enter" else "Ctrl+Shift+Enter"),
    Action("left", "左のパネルを開く・閉じる", "Alt+["),
    Action("right", "右のパネルを開く・閉じる", "Alt+]")
  ) ++ (1 to 9).map(n => Action(s"scene$n", s"シーン $n に切り替える", s"Shift+$n")) ++
    (1 to 9).map(n => Action(s"overlay$n", s"今のシーンの重ねる要素 $n の表示・非表示", s"Alt+$n")) ++
    (1 to 9).map(n => Action(s"se$n", s"SE $n を鳴らす(同時に鳴らせるプレイヤーの最初のもの)", s"$n"))

  /** 設定の画面でキーを待っている間は、ショートカットを動かさない */
  val capturing: RV[String] = RV("")

  def binding(id: String): String =
    Prefs.shortcuts.v.getOrElse(id, actions.find(_.id == id).map(_.default).getOrElse(""))

  /** 操作に割り当てたキーの表示 */
  def label(id: String): String = display(binding(id))

  /** キーの表示(Mac では記号) */
  def display(key: String): String =
    if (key.isEmpty) "なし"
    else if (isMac)
      key.replace("Ctrl+", "⌃").replace("Alt+", "⌥").replace("Shift+", "⇧").replace("Meta+", "⌘")
    else key

  private val named = Map(
    "BracketLeft" -> "[", "BracketRight" -> "]", "Minus" -> "-", "Equal" -> "=", "Semicolon" -> ";",
    "Quote" -> "'", "Comma" -> ",", "Period" -> ".", "Slash" -> "/", "Backslash" -> "\\", "Backquote" -> "`",
    "Space" -> "Space", "Enter" -> "Enter", "Tab" -> "Tab"
  )

  /** キーの押下を文字列にする. 修飾キーだけのときは空 */
  def keyOf(e: dom.KeyboardEvent): String = {
    val code = Fmt.str(e.asInstanceOf[js.Dynamic].code)
    val key =
      if (code.startsWith("Key")) code.drop(3)
      else if (code.startsWith("Digit")) code.drop(5)
      else if (code.matches("F[0-9]+")) code
      else named.getOrElse(code, "")
    if (key.isEmpty) ""
    else
      Seq(e.ctrlKey -> "Ctrl+", e.altKey -> "Alt+", e.shiftKey -> "Shift+", e.metaKey -> "Meta+").collect { case (true, p) => p }.mkString + key
  }

  def typing(e: dom.KeyboardEvent): Boolean = e.target match {
    case el: dom.Element => el.tagName == "INPUT" || el.tagName == "SELECT" || el.tagName == "TEXTAREA"
    case _               => false
  }

  // 番号付きの操作(scene1・overlay1・se1 など. scene は se で始まるので、形で見分ける)
  private val Scene = "scene([1-9])".r
  private val Overlay = "overlay([1-9])".r
  private val Se = "se([1-9])".r

  /** Esc: いちばん上のモーダルを閉じる(「閉じる」のボタンがあればそれを、なければ背景を押したのと同じ) */
  private def closeModal(): Unit = {
    val bgs = dom.document.querySelectorAll(".modal-bg")
    if (bgs.length > 0) {
      val bg = bgs(bgs.length - 1).asInstanceOf[dom.html.Element]
      Option(bg.querySelector("button[title='閉じる']")).map(_.asInstanceOf[dom.html.Element]).getOrElse(bg).click()
    }
  }

  def install(): Unit = {
    // 自動操作(TSUMAMI_AUTO の ui=...)
    if (Layout.isMain) Tauri.listen[String]("auto_ui") {
      case "shortcuts"            => Prefs.settingsOpen := true
      case "panels"               => Layout.menuOpen := true
      case "reset"                => Layout.reset()
      case v @ ("left" | "right") => Prefs.toggle(v == "left")
      case v =>
        // パネル: hide:<ID> / show:<ID> / detach:<ID> / dock:<ID> / into:<ID>:<別ウィンドウの ID> / close:<別ウィンドウの ID> /
        // mixer:<list|console> / move:<ID>:<left|right>[:<この前の ID>] / dialog:<add-video|add-audio>(追加のウィンドウを開く)
        v.split(":").toList match {
          case List("hide", id)                => Layout.hide(id)
          case List("show", id)                => Layout.show(id)
          case List("detach", id)              => Layout.detach(id)
          case List("dock", id)                => Layout.dock(id)
          case List("into", id, win)           => Layout.moveTo(id, win)
          case List("dialog", kind)            => Dialogs.open(kind)
          case List("mixer", view)             => Prefs.setMixerView(view)
          // 利用者が別ウィンドウを閉じたのと同じ(列に戻ることを確かめる)
          case List("close", id)               => Tauri.fire("panel_close", js.Dynamic.literal(id = id))
          case "move" :: id :: side :: before  => Layout.move(id, side == "left", before.headOption)
          case _                               => ()
        }
    }
    dom.window.addEventListener("keydown", (e: dom.KeyboardEvent) => {
      if (e.key == "Escape" && capturing.v.isEmpty) closeModal()
      val k = keyOf(e)
      // 文字の入力中は、修飾キー(Ctrl・Alt・⌘)の付いたものだけを受け付ける
      val plain = !e.ctrlKey && !e.altKey && !e.metaKey
      if (k.nonEmpty && capturing.v.isEmpty && !(plain && typing(e))) {
        actions.find(a => binding(a.id) == k).filterNot(a => notWhileTyping(a.id) && typing(e)).foreach { a =>
          e.preventDefault()
          // 押している間の操作は、キーの繰り返しを無視して、離したときに止める(Mix). SE もキーの繰り返しでは鳴らさない
          if (a.id == "talkback_hold") { if (!e.repeat) Mix.holdTalkback(e) }
          else if (Se.matches(a.id)) { if (!e.repeat) run(a.id) }
          else run(a.id)
        }
      }
    })
  }

  def run(id: String): Unit = id match {
    case "talkback" | "talkback_hold" => Mix.toggleTalkback()
    case "mute" =>
      Tauri.invoke[Boolean]("audio_toggle_mute").onComplete {
        case scala.util.Success(m) =>
          Store.refreshStrips()
          Store.toast(if (m) "マイクを止めました" else "マイクを出しました")
        case scala.util.Failure(e) => Store.error(e)
      }
    case "record" =>
      if (Store.recordingSince.v.nonEmpty)
        Tauri.invoke[js.Any]("record_stop").onComplete { r => r.failed.foreach(Store.error); Store.loadRecordings() }
      else Tauri.invoke[js.Any]("record_start", js.Dynamic.literal(all = true)).failed.foreach(Store.error)
    case "broadcast" | "preview" =>
      Tauri.invoke[js.Dynamic]("broadcast_status").foreach { st =>
        val live = st.live.asInstanceOf[Boolean]
        val on = if (id == "broadcast") live else st.composing.asInstanceOf[Boolean]
        // 配信中のプレビューのショートカットで、配信まで止めない
        if (id == "preview" && live) Store.toast("配信中はプレビューだけを止められません(配信を止めるときは配信のショートカット)")
        else if (on) { Tauri.fire("broadcast_stop"); Store.toast(if (id == "broadcast") "配信を止めました" else "プレビューを止めました") }
        else
          Tauri.invoke[js.Any]("broadcast_start", js.Dynamic.literal(live = id == "broadcast")).onComplete {
            case scala.util.Success(_) => if (id == "broadcast") Store.toast("配信を始めました")
            case scala.util.Failure(e) => Store.error(e)
          }
      }
    case "mark" =>
      Tauri.invoke[js.Dynamic]("record_mark").onComplete {
        case scala.util.Success(m) => Store.toast(s"マーカーを付けました: ${m.name}")
        case scala.util.Failure(e) => Store.error(e)
      }
    case Overlay(n) =>
      Tauri.invoke[Boolean]("broadcast_toggle_overlay", js.Dynamic.literal(id = n)).onComplete {
        case scala.util.Success(v) => Store.toast(if (v) s"重ねる要素 $n を出しました" else s"重ねる要素 $n を隠しました")
        case scala.util.Failure(e) => Store.error(e)
      }
    case "take" =>
      Tauri.invoke[String]("broadcast_take").onComplete {
        case scala.util.Success(name) => Store.toast(s"シーン: $name")
        case scala.util.Failure(e)    => Store.error(e)
      }
    case Se(n) =>
      val i = n.toInt - 1
      Tauri.invoke[js.Array[js.Dynamic]]("player_list").foreach { arr =>
        arr.find(p => !p.exclusive.asInstanceOf[Boolean]).filter(_.items.asInstanceOf[js.Array[js.Any]].length > i).foreach { p =>
          Tauri.invoke[js.Any]("player_play", js.Dynamic.literal(channel = p.channel, index = i, fadeMs = 0.0)).failed.foreach(Store.error)
        }
      }
    case "left"  => Prefs.toggle(true)
    case "right" => Prefs.toggle(false)
    case Scene(n) =>
      Tauri.invoke[js.Dynamic]("broadcast_config").foreach { c =>
        c.scenes.asInstanceOf[js.Array[js.Dynamic]].lift(n.toInt - 1).foreach { sc =>
          Tauri.invoke[Boolean]("broadcast_set_scene", js.Dynamic.literal(id = sc.id)).onComplete {
            case scala.util.Success(next) => Store.toast(if (next) s"次のシーン: ${sc.name}" else s"シーン: ${sc.name}")
            case scala.util.Failure(e) => Store.error(e)
          }
        }
      }
    case _ => ()
  }

  def set(id: String, key: String): Unit = {
    // 同じキーをほかの操作が使っていれば、そちらは「なし」にする
    val others = actions.filter(a => a.id != id && key.nonEmpty && binding(a.id) == key).map(_.id -> "")
    Prefs.shortcuts := Prefs.shortcuts.v ++ others + (id -> key)
    Prefs.save()
  }

  def reset(): Unit = {
    Prefs.shortcuts := Map.empty
    Prefs.save()
  }
}
