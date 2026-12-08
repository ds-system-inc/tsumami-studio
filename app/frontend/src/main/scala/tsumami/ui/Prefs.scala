package tsumami.ui

import io.github.ondeoma.scalactive.components.ComponentManager.*
import org.scalajs.dom
import scala.scalajs.js
import tsumami.tauri.Tauri
import tsumami.tauri.Tauri.given

/** UI の設定(データフォルダの `ui.json`): 左右のパネルの幅・開閉、キーボードショートカット、パネルの配置([[Layout]]) */
object Prefs {
  /** ショートカットの設定の画面を開いているか */
  val settingsOpen: RV[Boolean] = RV(false)
  val leftOpen: RV[Boolean] = RV(true)
  val rightOpen: RV[Boolean] = RV(true)
  /** 既定から変えたショートカット(操作の ID → キー. 空文字は「なし」) */
  val shortcuts: RV[Map[String, String]] = RV(Map.empty)
  /** 中央の「映像」(映像の追加と一覧)を 1 行にたたんでいるか */
  val videosMin: RV[Boolean] = RV(false)
  /** ミキサーの表示: `list`(横型)・`console`(縦型. ノブとフェーダー) */
  val mixerView: RV[String] = RV("list")
  private val defaultLeftW = 260.0
  private val defaultRightW = 340.0
  var leftW: Double = defaultLeftW
  var rightW: Double = defaultRightW

  val minW = 200.0
  val maxW = 640.0

  def load(): Unit =
    Tauri.invoke[js.Dynamic]("ui_prefs").foreach { p =>
      // 幅は範囲に収める. 開閉は書いていなければ開く
      def width(v: js.Any, d: Double) = Fmt.num(v).fold(d)(w => math.max(minW, math.min(maxW, w)))
      leftW = width(p.left_w, leftW)
      rightW = width(p.right_w, rightW)
      leftOpen := !(js.typeOf(p.left_open) == "boolean" && !Fmt.bool(p.left_open))
      rightOpen := !(js.typeOf(p.right_open) == "boolean" && !Fmt.bool(p.right_open))
      if (js.typeOf(p.shortcuts) == "object" && p.shortcuts != null)
        shortcuts := p.shortcuts.asInstanceOf[js.Dictionary[js.Any]].toMap.collect { case (k, v) if js.typeOf(v) == "string" => k -> v.asInstanceOf[String] }
      setMixerViewLocal(Fmt.str(p.mixer_view))
      videosMin := Fmt.bool(p.videos_min)
      applyWidths()
      Layout.load(p.layout)
    }

  /** 保存は主のウィンドウだけ(別ウィンドウのパネルが古い内容で上書きしないように) */
  def save(): Unit = if (Layout.isMain) {
    val p = js.Dynamic.literal(
      left_w = leftW,
      right_w = rightW,
      left_open = leftOpen.v,
      right_open = rightOpen.v,
      shortcuts = js.Dictionary(shortcuts.v.toSeq*),
      layout = Layout.toJs,
      mixer_view = mixerView.v,
      videos_min = videosMin.v
    )
    Tauri.fire("ui_set_prefs", js.Dynamic.literal(prefs = p))
  }

  def toggleVideos(): Unit = { videosMin := !videosMin.v; save() }

  /** パネルの幅は CSS の変数、閉じているパネルは html 要素のクラス(no-left / no-right)で指定する */
  def applyWidths(): Unit = {
    val root = dom.document.documentElement.asInstanceOf[dom.HTMLElement]
    root.style.setProperty("--left-w", s"${leftW.round}px")
    root.style.setProperty("--right-w", s"${rightW.round}px")
    root.classList.toggle("no-left", !leftOpen.v)
    root.classList.toggle("no-right", !rightOpen.v)
  }

  /** ミキサーの表示を切り替える. 別ウィンドウのミキサーからでも、すべてのウィンドウに知らせて主のウィンドウが保存する */
  private val mixerViews = Set("list", "console")

  private def setMixerViewLocal(v: String): Unit = if (mixerViews(v) && v != mixerView.v) mixerView := v

  def setMixerView(v: String): Unit =
    if (Tauri.available) Tauri.emit("ui_mixer_view", v) else setMixerViewLocal(v)

  def listenMixerView(): Unit =
    Tauri.listen[js.Any]("ui_mixer_view") { v =>
      setMixerViewLocal(Fmt.str(v))
      save()
    }

  def toggle(left: Boolean): Unit = {
    val rv = if (left) leftOpen else rightOpen
    rv := !rv.v
    applyWidths()
    save()
  }

  /** パネルの境目をドラッグして幅を変える. 境目をダブルクリックすると既定の幅に戻す */
  def drag(ev: dom.Event, left: Boolean): Unit = {
    val e = ev.asInstanceOf[dom.MouseEvent]
    e.preventDefault()
    val x0 = e.clientX
    val w0 = if (left) leftW else rightW
    dom.document.body.classList.add("resizing")
    lazy val move: js.Function1[dom.MouseEvent, Unit] = (m: dom.MouseEvent) => {
      val dx = m.clientX - x0
      val w = math.max(minW, math.min(maxW, if (left) w0 + dx else w0 - dx))
      if (left) leftW = w else rightW = w
      applyWidths()
    }
    lazy val up: js.Function1[dom.MouseEvent, Unit] = (_: dom.MouseEvent) => {
      dom.window.removeEventListener("mousemove", move)
      dom.window.removeEventListener("mouseup", up)
      dom.document.body.classList.remove("resizing")
      save()
    }
    dom.window.addEventListener("mousemove", move)
    dom.window.addEventListener("mouseup", up)
  }

  def resetWidth(left: Boolean): Unit = {
    if (left) leftW = defaultLeftW else rightW = defaultRightW
    applyWidths()
    save()
  }
}
