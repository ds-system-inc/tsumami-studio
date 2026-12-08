package tsumami.ui

import io.github.ondeoma.scalactive.components.ComponentManager.*
import org.scalajs.dom
import scala.scalajs.js
import tsumami.tauri.Tauri
import tsumami.tauri.Tauri.given

/** パネルの配置: 左右の列の並び・隠したもの・別ウィンドウ(データフォルダの `ui.json` の `layout`).
  *
  *   - 映像と配信(中央)は動かさない. 左右の列のパネルだけを並べ替え・隠し・別ウィンドウに出せる
  *   - 別ウィンドウは 1 つに複数のパネルを縦に並べられる. ID は `w1`・`w2`…、ラベル `panel-<ID>` で、同じ UI を `?win=<ID>` で開く(`PanelWindow`)
  *   - 別ウィンドウを閉じると、中のパネルは元の列に戻る. 最後のパネルを戻すとウィンドウを閉じる
  *   - 決めるのと保存は主のウィンドウだけが行う. 別ウィンドウの操作は主のウィンドウに頼み(`panel_dock`・`panel_move`)、
  *     主のウィンドウは変えるたびに配置を `panel_windows` で知らせる. 別ウィンドウの位置と大きさは Rust から `panel_rect` で届く
  */
object Layout {
  case class PanelDef(id: String, title: String, left: Boolean)
  case class Rect(x: Double, y: Double, w: Double, h: Double)
  /** 別ウィンドウ: 中のパネル(上から順)と、最後の位置と大きさ(まだなければ None) */
  case class Win(panels: List[String], rect: Option[Rect])

  val panels: List[PanelDef] = List(
    PanelDef("profile", "プロフィール・友達", true),
    PanelDef("connection", "接続", true),
    PanelDef("room", "ルーム", true),
    PanelDef("chat", "チャット", true),
    PanelDef("comments", "視聴者コメント", true),
    PanelDef("recording", "収録", true),
    PanelDef("output", "出力(モニター)", false),
    PanelDef("players", "SE・BGM", false),
    PanelDef("mixer", "ミキサー", false),
    PanelDef("health", "配信の状態", false)
  )

  def title(id: String): String = panels.find(_.id == id).map(_.title).getOrElse(id)

  private val known: Set[String] = panels.map(_.id).toSet

  private def validWin(id: String): Boolean = id.matches("w[0-9]{1,4}")

  /** このウィンドウが別ウィンドウなら、その ID(URL の `?win=`) */
  val windowId: Option[String] =
    Option(new dom.URLSearchParams(dom.window.location.search).get("win")).filter(validWin)

  /** このウィンドウが追加のウィンドウ(映像チャネル・音声チャネルの追加. `Dialogs`)なら、その種類(URL の `?dialog=`) */
  val dialog: Option[String] =
    Option(new dom.URLSearchParams(dom.window.location.search).get("dialog")).filter(Dialogs.kinds.contains)

  def isMain: Boolean = windowId.isEmpty && dialog.isEmpty

  /** 列の並び(隠したもの・別ウィンドウのものも含む) */
  private var left: List[String] = panels.filter(_.left).map(_.id)
  private var right: List[String] = panels.filterNot(_.left).map(_.id)
  /** 最初は隠しておくパネル(上のバーの「パネル」で出せる. 配信の状態は配信を始めると出す: Broadcast) */
  private val defaultHidden: Set[String] = Set("comments", "health")
  val hidden: RV[Set[String]] = RV(defaultHidden)
  /** 最小化したパネル(列では見出しだけを出す) */
  val collapsed: RV[Set[String]] = RV(Set.empty)
  /** 別ウィンドウ(ID → 中のパネルと位置) */
  val windows: RV[Map[String, Win]] = RV(Map.empty)
  /** このウィンドウ(別ウィンドウのとき)に並べるパネル */
  val windowPanels: RV[List[String]] = RV(Nil)
  /** 別ウィンドウの一覧(ID, 名前). 一覧の画面で「どのウィンドウに入れるか」を選ぶのに使う */
  val windowList: RV[List[(String, String)]] = RV(Nil)

  /** 列に表示するもの(UI が描く) */
  val leftShown: RV[List[String]] = RV(left)
  val rightShown: RV[List[String]] = RV(right)
  /** パネルごとの状態(一覧に出す): `shown`・`hidden`・`detached` */
  val status: RV[Map[String, String]] = RV(Map.empty)
  /** パネルの一覧(隠す・戻す)を開いているか */
  val menuOpen: RV[Boolean] = RV(false)

  /** パネルが入っている別ウィンドウ */
  def windowOf(id: String): Option[String] = windows.v.collectFirst { case (w, x) if x.panels.contains(id) => w }

  def winTitle(w: Win): String = w.panels.map(title).mkString("・")

  private def refresh(): Unit = {
    val inWin = windows.v.values.flatMap(_.panels).toSet
    val off = hidden.v ++ inWin
    val l = left.filterNot(off)
    val r = right.filterNot(off)
    if (l != leftShown.v) leftShown := l
    if (r != rightShown.v) rightShown := r
    val st = panels.map(p => p.id -> (if (inWin(p.id)) "detached" else if (hidden.v(p.id)) "hidden" else "shown")).toMap
    if (st != status.v) status := st
    val mine = windowId.flatMap(windows.v.get).map(_.panels).getOrElse(Nil)
    if (mine != windowPanels.v) windowPanels := mine
    val list = windows.v.toList.sortBy(_._1.drop(1).toIntOption.getOrElse(0)).map((id, w) => id -> winTitle(w))
    if (list != windowList.v) windowList := list
  }

  /** 前の版のパネルの ID → 今の ID(友達はプロフィールのパネルにまとめた) */
  private val renamed = Map("friends" -> "profile")

  /** 文字列の配列を読む. rename なら前の版の ID を今の ID に読み替える(隠したパネルは読み替えない. 片方だけ隠していたとき、まとめたパネルを隠さない) */
  private def strings(v: js.Any, rename: Boolean = true): List[String] =
    if (js.Array.isArray(v))
      v.asInstanceOf[js.Array[js.Any]].toList.filter(js.typeOf(_) == "string").map(_.asInstanceOf[String])
        .map(id => if (rename) renamed.getOrElse(id, id) else id).distinct
    else Nil

  private def rect(v: js.Dynamic): Option[Rect] =
    if (js.typeOf(v) != "object" || v == null) None
    else for (x <- Fmt.num(v.x); y <- Fmt.num(v.y); w <- Fmt.num(v.w); h <- Fmt.num(v.h)) yield Rect(x, y, w, h)

  /** `ui.json` の `layout` を読む. 知らない ID は捨て、載っていないパネルは既定の列の最後に足す */
  def load(p: js.Dynamic): Unit = {
    if (js.typeOf(p) == "object" && p != null) {
      val l = strings(p.left).filter(known).distinct
      val r = strings(p.right).filter(known).filterNot(l.contains).distinct
      val missing = panels.filterNot(d => l.contains(d.id) || r.contains(d.id))
      left = l ++ missing.filter(_.left).map(_.id)
      right = r ++ missing.filterNot(_.left).map(_.id)
      // 保存した配置に載っていなかったパネルは、最初の状態(既定で隠すものは隠す)にする
      hidden := strings(p.hidden, rename = false).filter(known).toSet ++ missing.map(_.id).filter(defaultHidden)
      windows := readWindows(p.windows)
      collapsed := strings(p.collapsed).filter(known).toSet
    }
    refresh()
    // 前回の別ウィンドウを開き直す
    if (isMain) windows.v.keys.foreach(open)
  }

  /** 別ウィンドウの一覧を読む. 知らないパネル・ほかのウィンドウと重なるパネルは捨て、空のウィンドウは捨てる */
  private def readWindows(d: js.Dynamic): Map[String, Win] =
    if (js.typeOf(d) != "object" || d == null) Map.empty
    else {
      var seen = Set.empty[String]
      d.asInstanceOf[js.Dictionary[js.Dynamic]].toList.sortBy(_._1).flatMap { (id, v) =>
        if (!validWin(id) || js.typeOf(v) != "object" || v == null) None
        else {
          val ps = strings(v.panels).filter(known).filterNot(seen).distinct
          seen ++= ps
          Option.when(ps.nonEmpty)(id -> Win(ps, rect(v.rect)))
        }
      }.toMap
    }

  private def windowsJs: js.Object = js.Dictionary(windows.v.toSeq.map { (id, w) =>
    id -> js.Dynamic.literal(
      panels = js.Array(w.panels*),
      rect = w.rect.map(x => js.Dynamic.literal(x = x.x, y = x.y, w = x.w, h = x.h).asInstanceOf[js.Any]).orNull
    ).asInstanceOf[js.Any]
  }*).asInstanceOf[js.Object]

  def toJs: js.Object = js.Dynamic.literal(
    left = js.Array(left*),
    right = js.Array(right*),
    hidden = js.Array(hidden.v.toSeq*),
    collapsed = js.Array(collapsed.v.toSeq*),
    windows = windowsJs
  )

  private def changed(): Unit = { refresh(); Prefs.save() }

  /** 別ウィンドウを変えた: 保存し、別ウィンドウに知らせ、空になったウィンドウを閉じる */
  private def setWindows(m: Map[String, Win]): Unit = {
    val before = windows.v.keySet
    windows := m.filter(_._2.panels.nonEmpty)
    changed()
    Tauri.emit("panel_windows", windowsJs)
    (before -- windows.v.keySet).foreach(w => Tauri.fire("panel_close", js.Dynamic.literal(id = w)))
  }

  /** id をどの別ウィンドウからも外した一覧 */
  private def without(id: String): Map[String, Win] = windows.v.map((w, x) => w -> x.copy(panels = x.panels.filterNot(_ == id)))

  // 知らない ID(自動操作・別ウィンドウからのイベント)は無視する
  def hide(id: String): Unit = if (known(id)) { hidden := hidden.v + id; changed() }

  def show(id: String): Unit = if (known(id)) { hidden := hidden.v - id; changed() }

  /** 最小化(見出しだけ)と元に戻すの切り替え */
  def toggleCollapsed(id: String): Unit = if (known(id)) {
    collapsed := (if (collapsed.v(id)) collapsed.v - id else collapsed.v + id)
    changed()
  }

  /** 別ウィンドウを開く(開いていれば題名を直して前に出す) */
  private def open(win: String): Unit = windows.v.get(win).foreach { w =>
    val args = js.Dynamic.literal(id = win, title = winTitle(w))
    w.rect.foreach(x => args.updateDynamic("rect")(js.Dynamic.literal(x = x.x, y = x.y, w = x.w, h = x.h)))
    Tauri.invoke[js.Any]("panel_open", args).failed.foreach { e =>
      tsumami.store.Store.error(e)
      closed(win)
    }
  }

  /** 新しい別ウィンドウに出す(隠していたら見せる) */
  def detach(id: String): Unit = if (known(id)) {
    val win = LazyList.from(1).map(n => s"w$n").find(w => !windows.v.contains(w)).get
    hidden := hidden.v - id
    setWindows(without(id) + (win -> Win(List(id), None)))
    open(win)
  }

  /** 別ウィンドウ win の下に入れる(列・ほかのウィンドウから動かす) */
  def moveTo(id: String, win: String): Unit =
    if (known(id) && windows.v.contains(win) && !windows.v(win).panels.contains(id)) {
      hidden := hidden.v - id
      val m = without(id)
      setWindows(m + (win -> m(win).copy(panels = m(win).panels :+ id)))
      open(win)
    }

  /** 列に戻す. ウィンドウが空になったら閉じる */
  def dock(id: String): Unit = windowOf(id).foreach { win =>
    setWindows(without(id))
    if (windows.v.contains(win)) open(win)
  }

  /** 別ウィンドウが閉じられた: 中のパネルを列に戻す */
  private def closed(win: String): Unit = if (windows.v.contains(win)) setWindows(windows.v - win)

  /** 別ウィンドウのパネルから「戻す」「このウィンドウに入れる」(主のウィンドウに頼む) */
  def requestDock(id: String): Unit = Tauri.emit("panel_dock", js.Dynamic.literal(id = id))

  def requestMove(id: String, win: String): Unit = Tauri.emit("panel_move", js.Dynamic.literal(id = id, win = win))

  /** 主のウィンドウ: 別ウィンドウが閉じられた・動いた(Rust から)、別ウィンドウからの頼み.
    * 別ウィンドウ: 主のウィンドウからの配置の知らせを受け、開いたときに今の配置を頼む */
  def listen(): Unit =
    if (isMain) {
      Tauri.listen[js.Dynamic]("panel_closed")(v => closed(Fmt.str(v.id)))
      Tauri.listen[js.Dynamic]("panel_dock")(v => dock(Fmt.str(v.id)))
      Tauri.listen[js.Dynamic]("panel_move")(v => moveTo(Fmt.str(v.id), Fmt.str(v.win)))
      Tauri.listen[js.Any]("panel_windows_request")(_ => Tauri.emit("panel_windows", windowsJs))
      Tauri.listen[js.Dynamic]("panel_rect") { v =>
        val id = Fmt.str(v.id)
        windows.v.get(id).foreach { w =>
          windows := windows.v + (id -> w.copy(rect = rect(v)))
          saveSoon()
        }
      }
    } else {
      Tauri.listen[js.Dynamic]("panel_windows") { v => windows := readWindows(v); refresh() }
      Tauri.emit("panel_windows_request", js.Dynamic.literal())
    }

  private var saveTimer = 0

  /** ウィンドウを動かしている間は何度も届くので、止まってから保存する */
  private def saveSoon(): Unit = {
    dom.window.clearTimeout(saveTimer)
    saveTimer = dom.window.setTimeout(() => Prefs.save(), 500)
  }

  /** 既定の配置に戻す(別ウィンドウは閉じる. 最小化も戻す). 既定で隠すパネルは隠す. ただし配信中は「配信の状態」を出したままにする */
  def reset(): Unit = {
    left = panels.filter(_.left).map(_.id)
    right = panels.filterNot(_.left).map(_.id)
    Tauri.invoke[js.Dynamic]("broadcast_status").onComplete { st =>
      val live = st.toOption.exists(s => js.typeOf(s.live) == "boolean" && s.live.asInstanceOf[Boolean])
      hidden := (if (live) defaultHidden - "health" else defaultHidden)
      collapsed := Set.empty
      setWindows(Map.empty)
    }
  }

  /** パネルを動かす: `side` の列の `before` の前(なければ最後)へ */
  def move(id: String, toLeft: Boolean, before: Option[String]): Unit = if (known(id)) {
    left = left.filterNot(_ == id)
    right = right.filterNot(_ == id)
    def insert(list: List[String]): List[String] = before.map(list.indexOf).filter(_ >= 0) match {
      case Some(i) => (list.take(i) :+ id) ++ list.drop(i)
      case None    => list :+ id
    }
    if (toLeft) left = insert(left) else right = insert(right)
    changed()
  }

  // ---- ドラッグで並べ替える(HTML のドラッグ&ドロップは WebView によって効かないので、マウスの動きで行う) ----

  private def boxes(): List[(dom.HTMLElement, Boolean)] = {
    def in(sel: String, l: Boolean) =
      dom.document.querySelectorAll(s"$sel .panel-box").toList.map(e => (e.asInstanceOf[dom.HTMLElement], l))
    in(".side-left", true) ++ in(".side-right", false)
  }

  /** マウスの位置に落としたときの行き先(左の列か, この前に入れるパネル) */
  private def target(x: Double, y: Double): Option[(Boolean, Option[String])] = {
    val sides = List((".side-left", true), (".side-right", false)).flatMap { case (sel, l) =>
      Option(dom.document.querySelector(sel)).map(e => (e.getBoundingClientRect(), l))
    }
    sides.find { case (r, _) => x >= r.left && x <= r.right && r.width > 0 }.map { case (_, l) =>
      val before = boxes().filter(_._2 == l).map(_._1).find { e =>
        val r = e.getBoundingClientRect()
        y < r.top + r.height / 2
      }
      (l, before.map(_.dataset("panel")))
    }
  }

  def startDrag(ev: dom.Event, id: String): Unit = {
    val e = ev.asInstanceOf[dom.MouseEvent]
    if (e.button != 0) return
    e.preventDefault()
    val mark = dom.document.createElement("div").asInstanceOf[dom.HTMLElement]
    mark.className = "drop-mark"
    mark.style.display = "none"
    dom.document.body.appendChild(mark)
    dom.document.body.classList.add("dragging-panel")
    val self = boxes().find(_._1.dataset("panel") == id).map(_._1)
    self.foreach(_.classList.add("dragging"))
    var dest: Option[(Boolean, Option[String])] = None
    lazy val move: js.Function1[dom.MouseEvent, Unit] = (m: dom.MouseEvent) => {
      dest = target(m.clientX, m.clientY)
      dest match {
        case Some((l, before)) =>
          val col = dom.document.querySelector(if (l) ".side-left" else ".side-right").getBoundingClientRect()
          val y = before.flatMap(b => boxes().find(_._1.dataset("panel") == b)).map(_._1.getBoundingClientRect().top - 5).getOrElse {
            boxes().filter(_._2 == l).lastOption.map(_._1.getBoundingClientRect().bottom + 3).getOrElse(col.top + 8)
          }
          mark.style.display = "block"
          mark.style.left = s"${col.left + 8}px"
          mark.style.width = s"${col.width - 16}px"
          mark.style.top = s"${y}px"
        case None => mark.style.display = "none"
      }
    }
    lazy val up: js.Function1[dom.MouseEvent, Unit] = (_: dom.MouseEvent) => {
      dom.window.removeEventListener("mousemove", move)
      dom.window.removeEventListener("mouseup", up)
      dom.document.body.removeChild(mark)
      dom.document.body.classList.remove("dragging-panel")
      self.foreach(_.classList.remove("dragging"))
      dest.filterNot { case (_, before) => before.contains(id) }.foreach { case (l, before) => Layout.move(id, l, before) }
    }
    dom.window.addEventListener("mousemove", move)
    dom.window.addEventListener("mouseup", up)
  }
}
