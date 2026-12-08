<script lang="scala">
import scala.scalajs.js
import org.scalajs.dom
import tsumami.tauri.Tauri
import Tauri.given
import tsumami.store.*

/** 送り先の設定. 解像度・fps は 0 なら合成と同じ */
case class OutRow(id: String, name: String, kind: String, url: String, key: String, enabled: Boolean, width: Int, height: Int, fps: Int, kbps: Int, akbps: Int, statusUrl: String = "")
case class SceneRow(id: String, name: String, layout: String, sources: List[String], main: String, color: String, image: String, labels: Boolean, layers: List[LayerRow], overlays: List[OverlayRow], preset: String)
/** シーンに重ねる要素. 位置・大きさは合成に対する割合(0〜1) */
case class OverlayRow(
    id: String, kind: String, visible: Boolean, line1: String, line2: String, path: String, timer: Boolean,
    x: Double, y: Double, size: Double, opacity: Double, color: String, band: Boolean, bandColor: String, bandAlpha: Int
)
/** 自由な配置の映像. crop は左・上・右・下から切る割合、rotation は度(どちらも配信の映像のドラッグで変える) */
case class LayerRow(source: String, x: Int, y: Int, w: Int, h: Int, z: Int, crop: List[Double] = List(0, 0, 0, 0), rotation: Double = 0)
case class OutStatus(id: String, name: String, kind: String, url: String, state: String, width: Int, height: Int, fps: Int, kbps: Double)
case class Status(composing: Boolean, live: Boolean, scene: String, speaker: String, outputs: List[OutStatus])

case class State(
    open: RV[Boolean] = RV(false),
    tab: RV[String] = RV("scenes"),
    width: RV[Int] = RV(1280),
    height: RV[Int] = RV(720),
    fps: RV[Int] = RV(30),
    transition: RV[String] = RV("300"),
    /** 切り替え方(fade / cut)と、次のシーン方式か */
    kind: RV[String] = RV("fade"),
    studio: RV[Boolean] = RV(false),
    /** 次のシーン(次のシーン方式で選んだもの)と、シーンのボタンを描き直すための番号 */
    next: RV[String] = RV(""),
    selRev: RV[Int] = RV(0),
    scenes: RV[List[SceneRow]] = RV(Nil),
    edit: RV[String] = RV(""),
    /** シーンの編集欄を描き直すための番号 */
    rev: RV[Int] = RV(0),
    outs: RV[List[OutRow]] = RV(Nil),
    sources: RV[List[String]] = RV(Nil),
    status: RV[Status] = RV(Status(false, false, "", "", Nil)),
    subs: Subs = Subs(),
    /** 今のシーンの重ねる要素のボタンを描き直すための番号 */
    ovRev: RV[Int] = RV(0)
)

val layouts = List("grid" -> "グリッド", "speaker" -> "話者を大きく", "solo" -> "1 人だけ", "pip" -> "ワイプ(ピクチャーインピクチャー)", "custom" -> "自由な配置")
val sizes = List((0, 0), (1920, 1080), (1280, 720), (960, 540), (854, 480), (640, 360))
val rates = List(0, 60, 30, 25, 24, 15)
val audioRates = List(64, 96, 128, 160, 192, 256)

def initState() = State()

def mounted(s: State): Unit = {
  load(s)
  // ウィンドウが隠れている間は読まない
  s.subs.every(1000)(poll(s))
  // 自動操作(TSUMAMI_AUTO の ui=broadcast-<タブ>)で設定を開く
  s.subs.listen[String]("auto_ui") { v =>
    if (v.startsWith("broadcast-")) { s.tab := v.stripPrefix("broadcast-"); if (!s.open.v) toggleSettings(s) }
  }
  // ショートカット・自動操作で重ねる要素の表示を変えたとき
  s.subs.listen[js.Any]("broadcast_config_changed")(_ => Tauri.invoke[js.Dynamic]("broadcast_config").foreach(c => apply(s, c)))
}

/** 設定を開く・閉じる. 開いたら見えるところまでスクロールする(プレビューの下にあるため) */
def toggleSettings(s: State): Unit = {
  s.open := !s.open.v
  if (s.open.v) {
    load(s)
    dom.window.setTimeout(() => {
      val el = dom.document.querySelector(".bc-settings")
      if (el != null) el.asInstanceOf[js.Dynamic].scrollIntoView(js.Dynamic.literal(behavior = "smooth", block = "start"))
    }, 100)
  }
}

def unmounted(s: State): Unit = s.subs.close()

def str(v: js.Dynamic): String = Fmt.str(v)

/** 映像の一覧を読み直す(カメラの追加・相手の入室で増える). 変わったときだけ入れ替える */
def loadSources(s: State): Unit =
  Tauri.invoke[js.Array[String]]("broadcast_sources").foreach { v =>
    val l = v.toList
    if (l != s.sources.v) s.sources := l
  }

def poll(s: State): Unit = {
  loadSources(s)
  Tauri.invoke[js.Dynamic]("broadcast_status").foreach { st =>
    val v = Status(
      st.composing.asInstanceOf[Boolean],
      st.live.asInstanceOf[Boolean],
      str(st.active_scene),
      str(st.speaker),
      st.outputs.asInstanceOf[js.Array[js.Dynamic]].toList.map(o =>
        OutStatus(str(o.id), str(o.name), str(o.kind), str(o.url), str(o.state), o.width.asInstanceOf[Int], o.height.asInstanceOf[Int], o.fps.asInstanceOf[Int], o.sent_kbps.asInstanceOf[Double])
      )
    )
    val nx = str(st.next_scene)
    if (nx != s.next.v || v.scene != s.status.v.scene) { s.next := nx; s.selRev := s.selRev.v + 1 }
    if (v != s.status.v) {
      // 配信を始めたら、隠してある「配信の状態」のパネルを出す
      if (v.live && !s.status.v.live && Layout.hidden.v("health")) Layout.show("health")
      val sceneChanged = v.scene != s.status.v.scene
      s.status := v
      if (sceneChanged) s.ovRev := s.ovRev.v + 1
    }
  }
}

def hex(c: js.Array[Int]): String = "#" + c.toList.map(v => f"$v%02x").mkString

def apply(s: State, c: js.Dynamic): Unit = {
  s.width := c.width.asInstanceOf[Int]
  s.height := c.height.asInstanceOf[Int]
  s.fps := c.fps.asInstanceOf[Int]
  s.transition := c.transition_ms.toString
  s.kind := str(c.transition)
  s.studio := Fmt.bool(c.studio)
  s.outs := c.outputs.asInstanceOf[js.Array[js.Dynamic]].toList.map(o =>
    OutRow(str(o.id), str(o.name), str(o.kind), str(o.url), str(o.key), o.enabled.asInstanceOf[Boolean], o.width.asInstanceOf[Int], o.height.asInstanceOf[Int], o.fps.asInstanceOf[Int], o.bitrate_kbps.asInstanceOf[Int], o.audio_kbps.asInstanceOf[Int], str(o.status_url))
  )
  s.scenes := c.scenes.asInstanceOf[js.Array[js.Dynamic]].toList.map(sc =>
    SceneRow(
      str(sc.id), str(sc.name), str(sc.layout), sc.sources.asInstanceOf[js.Array[String]].toList, str(sc.main),
      hex(sc.background.color.asInstanceOf[js.Array[Int]]), str(sc.background.image), sc.labels.asInstanceOf[Boolean],
      sc.layers.asInstanceOf[js.Array[js.Dynamic]].toList.map(l => LayerRow(str(l.source), l.x.asInstanceOf[Int], l.y.asInstanceOf[Int], l.w.asInstanceOf[Int], l.h.asInstanceOf[Int], l.z.asInstanceOf[Int], Fmt.arr(l.crop).map(c => Fmt.num(c.asInstanceOf[js.Any]).getOrElse(0.0)).padTo(4, 0.0), Fmt.num(l.rotation).getOrElse(0.0))),
      sc.overlays.asInstanceOf[js.Array[js.Dynamic]].toList.map(o => {
        val bc = o.band_color.asInstanceOf[js.Array[Int]]
        OverlayRow(
          str(o.id), str(o.kind), o.visible.asInstanceOf[Boolean], str(o.line1), str(o.line2), str(o.path),
          Fmt.bool(o.timer),
          o.x.asInstanceOf[Double], o.y.asInstanceOf[Double], o.size.asInstanceOf[Double], o.opacity.asInstanceOf[Double],
          hex(o.color.asInstanceOf[js.Array[Int]]), o.band.asInstanceOf[Boolean], hex(js.Array(bc(0), bc(1), bc(2))), bc(3)
        )
      }),
      str(sc.mixer_preset)
    )
  )
  if (!s.scenes.v.exists(_.id == s.edit.v)) s.edit := str(c.active_scene)
  s.rev := s.rev.v + 1
  s.ovRev := s.ovRev.v + 1
}

def load(s: State): Unit = {
  Tauri.invoke[js.Dynamic]("broadcast_config").foreach(c => apply(s, c))
  poll(s)
}

def color(h: String): js.Array[Int] = {
  val v = Integer.parseInt(h.stripPrefix("#").padTo(6, '0'), 16)
  js.Array((v >> 16) & 255, (v >> 8) & 255, v & 255)
}

/** 設定を保存する(変えるたびに保存し、合成中ならすぐ反映される) */
/** 設定を保存する. known を渡すと、保存のあとで増えたシーン(複製して足したもの)を編集の対象にする */
def save(s: State, known: Option[Set[String]] = None): Unit = {
  val outputs = js.Array(s.outs.v.map(o =>
    js.Dynamic.literal(id = o.id, name = o.name, kind = o.kind, url = o.url, key = o.key, enabled = o.enabled, width = o.width, height = o.height, fps = o.fps, bitrate_kbps = o.kbps, audio_kbps = o.akbps, status_url = o.statusUrl)
  )*)
  val scenes = js.Array(s.scenes.v.map(sc =>
    js.Dynamic.literal(
      id = sc.id, name = sc.name, layout = sc.layout, sources = js.Array(sc.sources*), main = sc.main,
      background = js.Dynamic.literal(color = color(sc.color), image = sc.image), labels = sc.labels,
      layers = js.Array(sc.layers.map(l => js.Dynamic.literal(source = l.source, x = l.x, y = l.y, w = l.w, h = l.h, z = l.z, crop = js.Array(l.crop*), rotation = l.rotation))*),
      overlays = js.Array(sc.overlays.map(o =>
        js.Dynamic.literal(
          id = o.id, kind = o.kind, visible = o.visible, line1 = o.line1, line2 = o.line2, path = o.path, timer = o.timer,
          x = o.x, y = o.y, size = o.size, opacity = o.opacity, color = color(o.color), band = o.band,
          band_color = color(o.bandColor).concat(js.Array(o.bandAlpha))
        )
      )*),
      mixer_preset = sc.preset
    )
  )*)
  val active = if (s.status.v.scene.nonEmpty) s.status.v.scene else s.scenes.v.headOption.map(_.id).getOrElse("")
  val config = js.Dynamic.literal(
    width = s.width.v, height = s.height.v, fps = s.fps.v,
    transition_ms = s.transition.v.toIntOption.getOrElse(300),
    transition = s.kind.v, studio = s.studio.v,
    scenes = scenes, active_scene = active, outputs = outputs
  )
  Tauri.invoke[js.Dynamic]("broadcast_set_config", js.Dynamic.literal(config = config)).onComplete {
    case scala.util.Success(c) =>
      apply(s, c)
      known.foreach(k => s.scenes.v.find(sc => !k(sc.id)).foreach(sc => s.edit := sc.id))
    case scala.util.Failure(e) => Store.error(e)
  }
}

/** 実行中の操作(表示が変わるのは次の poll なので、その間の二度押しを捨てる) */
private var inFlight = Set.empty[String]

def run(s: State, cmd: String, args: js.Object = js.Dynamic.literal()): Unit = {
  val k = cmd + js.JSON.stringify(args)
  if (!inFlight(k)) {
    inFlight += k
    Tauri.invoke[js.Any](cmd, args).onComplete { r =>
      inFlight -= k
      r.failed.foreach(Store.error)
      poll(s)
    }
  }
}

/** シーンを選ぶ. 次のシーン方式なら次のシーンに置き、そうでなければすぐ本番に出す */
def setScene(s: State, id: String): Unit = {
  if (s.studio.v) s.next := id else s.status := s.status.v.copy(scene = id)
  s.selRev := s.selRev.v + 1
  run(s, "broadcast_set_scene", js.Dynamic.literal(id = id))
}

/** 次のシーンを本番に出す */
def take(s: State): Unit = run(s, "broadcast_take")

def sceneClass(s: State, id: String): String =
  if (s.status.v.scene == id) "primary" else if (s.studio.v && s.next.v == id) "next" else ""

def nextName(s: State): String = s.scenes.v.find(_.id == s.next.v).map(_.name).getOrElse("(シーンのボタンで選ぶ)")

def takeKey: String = Shortcuts.label("take")

def setKind(s: State, e: dom.Event): Unit = { s.kind := Ev.value(e); save(s) }

def setStudio(s: State, on: Boolean): Unit = { s.studio := on; s.selRev := s.selRev.v + 1; save(s) }


// シーンの編集
def editing(s: State): List[SceneRow] = s.scenes.v.filter(_.id == s.edit.v)

def setEdit(s: State, f: SceneRow => SceneRow): Unit = {
  s.scenes := s.scenes.v.map(sc => if (sc.id == s.edit.v) f(sc) else sc)
  save(s)
}

def selectEdit(s: State, e: dom.Event): Unit = { s.edit := Ev.value(e); s.rev := s.rev.v + 1 }

def clearImage(s: State): Unit = setEdit(s, _.copy(image = ""))


def setOutSize(s: State, i: Int, e: dom.Event): Unit = {
  val (w, h) = parseSize(e)
  setOut(s, i, _.copy(width = w, height = h))
}

def setCanvasSize(s: State, e: dom.Event): Unit = {
  val (w, h) = parseSize(e)
  s.width := w
  s.height := h
  save(s)
}

def setCanvasFps(s: State, e: dom.Event): Unit = { s.fps := Ev.int(e); save(s) }

def setTransition(s: State, e: dom.Event): Unit = { s.transition := Ev.value(e); save(s) }

def addScene(s: State): Unit = {
  val base = editing(s).headOption.getOrElse(SceneRow("", "", "grid", Nil, "", "#17191e", "", true, Nil, Nil, ""))
  // 重ねる要素の ID は保存のときに付け直す
  s.scenes := s.scenes.v :+ base.copy(id = "", name = s"シーン ${s.scenes.v.size + 1}", overlays = base.overlays.map(_.copy(id = "")))
  s.edit := ""
  save(s, Some(s.scenes.v.map(_.id).filter(_.nonEmpty).toSet))
}

def removeScene(s: State): Unit = if (s.scenes.v.size > 1) {
  s.scenes := s.scenes.v.filterNot(_.id == s.edit.v)
  s.edit := s.scenes.v.head.id
  save(s)
}

def moveScene(s: State, d: Int): Unit = {
  val i = s.scenes.v.indexWhere(_.id == s.edit.v)
  val j = i + d
  if (i >= 0 && j >= 0 && j < s.scenes.v.size) {
    val v = s.scenes.v
    s.scenes := v.updated(i, v(j)).updated(j, v(i))
    save(s)
  }
}

def toggleSource(s: State, src: String, on: Boolean): Unit = setEdit(s, sc => {
  // 何も選んでいない(すべて)状態から外すときは、ほかをすべて選んだ状態にする
  val cur = if (sc.sources.isEmpty) s.sources.v else sc.sources
  val next = if (on) (cur :+ src).distinct else cur.filterNot(_ == src)
  sc.copy(sources = if (next.toSet == s.sources.v.toSet) Nil else next)
})

def used(sc: SceneRow, src: String): Boolean = sc.sources.isEmpty || sc.sources.contains(src)

def pickImage(s: State): Unit =
  Tauri.invoke[js.Any]("broadcast_pick_background").onComplete {
    case scala.util.Success(p) => if (Fmt.has(p)) setEdit(s, _.copy(image = p.toString))
    case scala.util.Failure(e) => Store.error(e)
  }

def fileName(p: String): String = p.split("[/\\\\]").lastOption.getOrElse(p)

def setLayer(s: State, src: String, f: LayerRow => LayerRow): Unit = setEdit(s, sc => {
  val cur = sc.layers.find(_.source == src).getOrElse(LayerRow(src, 0, 0, s.width.v / 2, s.height.v / 2, sc.layers.size))
  sc.copy(layers = sc.layers.filterNot(_.source == src) :+ f(cur))
})

def layerOn(s: State, src: String, on: Boolean): Unit =
  if (on) setLayer(s, src, identity) else setEdit(s, sc => sc.copy(layers = sc.layers.filterNot(_.source == src)))

def layerOf(sc: SceneRow, src: String): Option[LayerRow] = sc.layers.find(_.source == src)

// 送り先の編集
def addOut(s: State, kind: String): Unit = {
  s.outs := s.outs.v :+ OutRow("", "", kind, if (kind == "rtmp") "rtmp://" else "https://", "", true, 0, 0, 0, 3000, 128)
  save(s)
}

def setOut(s: State, i: Int, f: OutRow => OutRow): Unit = {
  s.outs := s.outs.v.updated(i, f(s.outs.v(i)))
  save(s)
}

def removeOut(s: State, i: Int): Unit = {
  s.outs.v.lift(i).foreach(o => if (s.status.v.outputs.exists(st => st.id == o.id && st.state != "off")) Tauri.fire("broadcast_stop_output", js.Dynamic.literal(id = o.id)))
  s.outs := s.outs.v.patch(i, Nil, 1)
  save(s)
}

def sizeKey(w: Int, h: Int): String = s"${w}x$h"
def sizeLabel(w: Int, h: Int): String = if (w == 0) "合成と同じ" else s"$w × $h"
def sizeOptions(w: Int, h: Int, base: Boolean): List[(Int, Int)] = {
  val l = if (base) sizes else sizes.filter(_._1 > 0)
  if (l.contains((w, h))) l else l :+ (w, h)
}
def parseSize(e: dom.Event): (Int, Int) = {
  val v = Ev.value(e).split("x")
  (v(0).toInt, v(1).toInt)
}
def rateLabel(f: Int): String = if (f == 0) "合成と同じ" else s"$f fps"
def rateOptions(f: Int, base: Boolean): List[Int] = {
  val l = if (base) rates else rates.filter(_ > 0)
  if (l.contains(f)) l else l :+ f
}

def label(src: String): String = Store.sourceLabel(src)

def stateText(st: String): String = st match {
  case "off"        => "停止中"
  case "live"       => "配信中"
  case "connecting" => "接続中…"
  case "closed"     => "止まりました"
  case other        => other
}

def stateClass(st: String): String = st match {
  case "live"                       => "st-live"
  case "off" | "connecting"         => "muted"
  case _                            => "st-err"
}

def running(st: String): Boolean = st == "live" || st == "connecting" || st == "closed"

def outTitle(o: OutStatus): String = if (o.name.nonEmpty) o.name else o.url

// 重ねる要素(テロップ・画像・時計)
def newOverlay(kind: String, path: String = "", timer: Boolean = false): OverlayRow = kind match {
  case "image" => OverlayRow("", kind, true, "", "", path, false, 0.78, 0.04, 0.18, 1.0, "#ffffff", false, "#000000", 170)
  case "clock" => OverlayRow("", kind, true, "", "", "", timer, 0.03, 0.04, 0.045, 1.0, "#ffffff", true, "#000000", 170)
  case _       => OverlayRow("", "text", true, "名前", "肩書き", "", false, 0.05, 0.75, 0.055, 1.0, "#ffffff", true, "#000000", 170)
}

def addOverlay(s: State, o: OverlayRow): Unit = setEdit(s, sc => sc.copy(overlays = sc.overlays :+ o))

def pickOverlayImage(s: State): Unit =
  Tauri.invoke[js.Any]("broadcast_pick_background", js.Dynamic.literal(overlay = true)).onComplete {
    case scala.util.Success(p) => if (Fmt.has(p)) addOverlay(s, newOverlay("image", p.toString))
    case scala.util.Failure(e) => Store.error(e)
  }

def setOverlay(s: State, i: Int, f: OverlayRow => OverlayRow): Unit =
  setEdit(s, sc => sc.copy(overlays = sc.overlays.lift(i).fold(sc.overlays)(o => sc.overlays.updated(i, f(o)))))

def removeOverlay(s: State, i: Int): Unit = setEdit(s, sc => sc.copy(overlays = sc.overlays.patch(i, Nil, 1)))

def moveOverlay(s: State, i: Int, d: Int): Unit = setEdit(s, sc => {
  val j = i + d
  if (j < 0 || j >= sc.overlays.size) sc
  else sc.copy(overlays = sc.overlays.updated(i, sc.overlays(j)).updated(j, sc.overlays(i)))
})

/** 割合(0〜1)を % の数字で入出力する */
def pctText(v: Double): String = math.round(v * 100).toString
def pctOf(e: dom.Event, d: Double): Double = Ev.numOr(e, d * 100) / 100

def overlayTitle(o: OverlayRow): String = o.kind match {
  case "image" => s"画像: ${fileName(o.path)}"
  case "clock" => if (o.timer) "タイマー(配信の経過時間)" else "時計"
  case _       => if (o.line1.nonEmpty) o.line1 else "(テロップ)"
}

def overlayKind(o: OverlayRow): String = o.kind match {
  case "image" => "画像"
  case "clock" => if (o.timer) "タイマー" else "時計"
  case _       => "テロップ"
}

/** 今のシーンの重ねる要素(配信中にすぐ出し入れするボタン用) */
def activeOverlays(s: State): List[OverlayRow] =
  s.scenes.v.find(_.id == s.status.v.scene).orElse(s.scenes.v.headOption).map(_.overlays).getOrElse(Nil)

def toggleOverlay(s: State, o: OverlayRow): Unit =
  Tauri.invoke[Boolean]("broadcast_toggle_overlay", js.Dynamic.literal(id = o.id)).failed.foreach(Store.error)

def overlayKey(i: Int): String = if (i < 9) Shortcuts.label(s"overlay${i + 1}") else ""

def sceneKey(i: Int): String = if (i < 9) Shortcuts.label(s"scene${i + 1}") else ""
</script>

<template>
  <div class="panel broadcast">
    <div class="row wrap">
      <b>配信</b>
      <span v-if="s.status.mapC(_.live)" class="live-badge">● LIVE</span>
      <span v-if="s.status.mapC(_.speaker.nonEmpty)" class="muted small">話している人: {{ s.status.mapC(_.speaker) }}</span>
      <span class="grow"></span>
      <button v-if="s.status.mapC(!_.composing)" @click='run(s, "broadcast_start", js.Dynamic.literal(live = false))'>プレビュー</button>
      <button v-if="s.status.mapC(!_.live)" class="primary" title="「すべて開始で使う」の送り先すべてに配信します" @click='run(s, "broadcast_start", js.Dynamic.literal(live = true))'>すべて開始</button>
      <button v-if="s.status.mapC(_.composing)" class="danger" title="すべての送り先とプレビューを止めます" @click='Dialogs.confirm("すべて停止", "すべての送り先への配信とプレビューを止めます.", "止める")(run(s, "broadcast_stop"))'>すべて停止</button>
      <button @click="toggleSettings(s)">{{ s.open.mapC(o => if (o) "設定を閉じる" else "設定") }}</button>
    </div>

    <div class="scene-bar">
      <button v-for="(sc, i) in s.scenes" :class="s.selRev.mapC(_ => sceneClass(s, sc.id))" :title="sc.name" @click="setScene(s, sc.id)">{{ sc.name }}<span class="hint">{{ sceneKey(i) }}</span></button>
    </div>

    <div v-if="s.studio" class="row next-bar">
      <span class="small muted">次のシーン:</span>
      <b class="grow small ellipsis">{{ s.selRev.mapC(_ => nextName(s)) }}</b>
      <button class="primary" title="次のシーンを本番に出します(本番だったシーンが次のシーンになります)" :disabled="s.selRev.mapC(_ => s.next.v.isEmpty)" @click="take(s)">切り替え<span class="hint">{{ takeKey }}</span></button>
    </div>
    <div v-if="s.selRev.mapC(_ => s.studio.v && s.status.v.composing && s.next.v.nonEmpty)" class="program next-preview">
      <div class="video-tile" data-video-source="program_next"><span class="label">次のシーン</span></div>
    </div>

    <div class="scene-bar overlay-bar">
      <button v-for="(o, i) in s.ovRev.mapC(_ => activeOverlays(s))" :class='if (o.visible) "primary" else ""' :title='"表示・非表示を切り替える: " + overlayTitle(o)' @click="toggleOverlay(s, o)">{{ overlayTitle(o) }}<span class="hint">{{ overlayKey(i) }}</span></button>
    </div>

    <div v-if="s.status.mapC(_.composing)" class="program">
      <div class="video-tile" data-video-source="program"><span class="label">配信の映像</span><ProgramEditor /></div>
    </div>

    <div class="outputs">
      <div v-for="o in s.status.mapC(_.outputs)" class="output">
        <span class="kind">{{ o.kind.toUpperCase }}</span>
        <span class="grow ellipsis mono small" :title="o.url">{{ outTitle(o) }}</span>
        <span class="muted small">{{ o.width }}×{{ o.height }} {{ o.fps }}fps</span>
        <span v-if='o.state == "live"' class="muted small mono">{{ Fmt.rate(o.kbps) }}</span>
        <span class="small" :class="stateClass(o.state)">{{ stateText(o.state) }}</span>
        <button v-if="!running(o.state)" class="small" @click='run(s, "broadcast_start_output", js.Dynamic.literal(id = o.id))'>開始</button>
        <button v-if="running(o.state)" class="small danger" @click='run(s, "broadcast_stop_output", js.Dynamic.literal(id = o.id))'>停止</button>
      </div>
      <div v-if="s.status.mapC(_.outputs.isEmpty)" class="muted small">送り先はまだありません. 「設定」の「送り先」から WHIP・RTMP の送り先を追加してください</div>
    </div>

    <div v-if="s.open" class="col bc-settings">
      <div class="tabs">
        <button :class='s.tab.mapC(t => if (t == "scenes") "on" else "")' @click='s.tab := "scenes"'>シーン</button>
        <button :class='s.tab.mapC(t => if (t == "outputs") "on" else "")' @click='s.tab := "outputs"'>送り先</button>
        <button :class='s.tab.mapC(t => if (t == "canvas") "on" else "")' @click='s.tab := "canvas"'>合成</button>
      </div>

      <template v-if='s.tab.mapC(_ == "scenes")'>
        <div class="row wrap">
          <span class="lbl">シーン</span>
          <select class="grow" @change="selectEdit(s, event)">
            <option v-for="sc in s.rev.mapC(_ => s.scenes.v)" :value="sc.id" :selected="sc.id == s.edit.v">{{ sc.name }}</option>
          </select>
          <button class="icon" title="前へ" @click="moveScene(s, -1)">↑</button>
          <button class="icon" title="後ろへ" @click="moveScene(s, 1)">↓</button>
          <button @click="addScene(s)">＋ 複製して追加</button>
          <button class="danger" :disabled="s.scenes.mapC(_.size <= 1)" @click='Dialogs.confirm("シーンの削除", "編集中のシーンを削除します.", "削除")(removeScene(s))'>削除</button>
        </div>
        <div v-for="sc in s.rev.mapC(_ => editing(s))" class="card">
          <div class="row">
            <span class="lbl">名前</span>
            <input type="text" class="grow" :value="sc.name" @change="setEdit(s, _.copy(name = Ev.value(event)))">
          </div>
          <div class="row">
            <span class="lbl">配置</span>
            <select class="grow" @change="setEdit(s, _.copy(layout = Ev.value(event)))">
              <option v-for="l in layouts" :value="l._1" :selected="l._1 == sc.layout">{{ l._2 }}</option>
            </select>
          </div>
          <div v-if='sc.layout == "solo" || sc.layout == "pip"' class="row">
            <span class="lbl">大きく出す</span>
            <select class="grow" @change="setEdit(s, _.copy(main = Ev.value(event)))">
              <option value="" :selected="sc.main.isEmpty">話している人(音声のメーターで判断)</option>
              <option v-for="src in s.sources" :value="src" :selected="src == sc.main">{{ label(src) }}</option>
            </select>
          </div>
          <div v-if='sc.layout == "speaker"' class="muted small">話している人(音声のメーターで判断. SE・BGM は除く)を大きく、ほかの人を下に小さく並べます</div>
          <div class="row">
            <span class="lbl">背景</span>
            <input type="color" :value="sc.color" @change="setEdit(s, _.copy(color = Ev.value(event)))">
            <span class="grow ellipsis small" :title="sc.image">{{ if (sc.image.isEmpty) "画像なし(単色)" else fileName(sc.image) }}</span>
            <button class="small" @click="pickImage(s)">画像を選ぶ…</button>
            <button v-if="sc.image.nonEmpty" class="small" @click="clearImage(s)">外す</button>
          </div>
          <label class="small"><input type="checkbox" :checked="sc.labels" @change="setEdit(s, _.copy(labels = Ev.checked(event)))"> 名前のラベルを出す</label>
          <div class="row" title="このシーンに切り替えたときに、ミキサーの設定(ミキサーのパネルで保存したもの)も呼び出します">
            <span class="lbl">ミキサー</span>
            <select class="grow" @change="setEdit(s, _.copy(preset = Ev.value(event)))">
              <option value="" :selected="sc.preset.isEmpty">一緒に呼び出さない</option>
              <option v-for="p in Mix.presets.mapC(l => if (sc.preset.isEmpty || l.contains(sc.preset)) l else l :+ sc.preset)" :value="p" :selected="p == sc.preset">{{ p }}</option>
            </select>
          </div>
          <template v-if='sc.layout != "custom"'>
            <div class="muted small">使う映像(すべて選んだ状態では、後から加わった映像も使います)</div>
            <div class="src-list">
              <label v-for="src in s.sources" class="small"><input type="checkbox" :checked="used(sc, src)" @change="toggleSource(s, src, Ev.checked(event))"> {{ label(src) }}</label>
              <span v-if="s.sources.mapC(_.isEmpty)" class="muted small">映像はまだありません</span>
            </div>
          </template>
          <div class="row small"><b class="grow">重ねる要素(後ろのものほど手前)</b></div>
          <div v-for="(o, i) in sc.overlays" class="overlay-item col">
            <div class="row small">
              <span class="kind">{{ overlayKind(o) }}</span>
              <label class="grow"><input type="checkbox" :checked="o.visible" @change="setOverlay(s, i, _.copy(visible = Ev.checked(event)))"> 表示する</label>
              <button class="icon" title="奥へ" @click="moveOverlay(s, i, -1)">↑</button>
              <button class="icon" title="手前へ" @click="moveOverlay(s, i, 1)">↓</button>
              <button class="icon" title="削除" @click="removeOverlay(s, i)">×</button>
            </div>
            <template v-if='o.kind == "text"'>
              <input type="text" placeholder="1 行目" :value="o.line1" @change="setOverlay(s, i, _.copy(line1 = Ev.value(event)))">
              <input type="text" placeholder="2 行目(なくてもよい. 小さめの文字)" :value="o.line2" @change="setOverlay(s, i, _.copy(line2 = Ev.value(event)))">
            </template>
            <div v-if='o.kind == "image"' class="row small">
              <span class="grow ellipsis" :title="o.path">{{ fileName(o.path) }}</span>
            </div>
            <div v-if='o.kind == "clock"' class="row small">
              <select @change='setOverlay(s, i, _.copy(timer = Ev.value(event) == "timer"))'>
                <option value="clock" :selected="!o.timer">時計(今の時刻)</option>
                <option value="timer" :selected="o.timer">タイマー(配信を始めてからの時間)</option>
              </select>
            </div>
            <div class="row wrap small">
              <span>位置 x</span><input type="number" class="num" min="0" max="100" :value="pctText(o.x)" @change="setOverlay(s, i, _.copy(x = pctOf(event, o.x)))"><span>%</span>
              <span>y</span><input type="number" class="num" min="0" max="100" :value="pctText(o.y)" @change="setOverlay(s, i, _.copy(y = pctOf(event, o.y)))"><span>%</span>
              <span>{{ if (o.kind == "image") "幅" else "文字の高さ" }}</span><input type="number" class="num" min="1" max="100" :value="pctText(o.size)" @change="setOverlay(s, i, _.copy(size = pctOf(event, o.size)))"><span>%</span>
              <span>不透明度</span><input type="number" class="num" min="0" max="100" :value="pctText(o.opacity)" @change="setOverlay(s, i, _.copy(opacity = pctOf(event, o.opacity)))"><span>%</span>
            </div>
            <div v-if='o.kind != "image"' class="row wrap small">
              <span>文字の色</span><input type="color" :value="o.color" @change="setOverlay(s, i, _.copy(color = Ev.value(event)))">
              <label><input type="checkbox" :checked="o.band" @change="setOverlay(s, i, _.copy(band = Ev.checked(event)))"> 背景の帯</label>
              <input v-if="o.band" type="color" :value="o.bandColor" @change="setOverlay(s, i, _.copy(bandColor = Ev.value(event)))">
              <span v-if="o.band">濃さ</span>
              <input v-if="o.band" type="number" class="num" min="0" max="255" :value="o.bandAlpha.toString" @change="setOverlay(s, i, _.copy(bandAlpha = Ev.intOr(event, o.bandAlpha).max(0).min(255)))">
            </div>
          </div>
          <div class="row wrap">
            <button class="small" @click='addOverlay(s, newOverlay("text"))'>＋ テロップ</button>
            <button class="small" @click="pickOverlayImage(s)">＋ 画像…</button>
            <button class="small" @click='addOverlay(s, newOverlay("clock"))'>＋ 時計</button>
            <button class="small" @click='addOverlay(s, newOverlay("clock", timer = true))'>＋ タイマー</button>
          </div>
          <div class="muted small">位置は合成の左上からの割合. 配信中は、配信のパネルのボタンかショートカット({{ Shortcuts.label("overlay1") }} 〜)で表示を切り替えられます(フェードの長さは「合成」の切り替えと同じ)</div>
          <template v-if='sc.layout == "custom"'>
            <div class="row small muted"><span class="grow">映像(合成の画素で指定. 配信の映像をドラッグしても変えられる)</span><span class="num">x</span><span class="num">y</span><span class="num">幅</span><span class="num">高さ</span><span class="num">重なり</span><span class="num">回転</span></div>
            <div v-for="src in s.sources" class="row small">
              <label class="grow ellipsis"><input type="checkbox" :checked="layerOf(sc, src).nonEmpty" @change="layerOn(s, src, Ev.checked(event))"> {{ label(src) }}</label>
              <span v-for="l in layerOf(sc, src).toList" class="row">
                <input type="number" class="num" :value="l.x.toString" @change="setLayer(s, src, _.copy(x = Ev.intOr(event, l.x)))">
                <input type="number" class="num" :value="l.y.toString" @change="setLayer(s, src, _.copy(y = Ev.intOr(event, l.y)))">
                <input type="number" class="num" :value="l.w.toString" @change="setLayer(s, src, _.copy(w = Ev.intOr(event, l.w).max(1)))">
                <input type="number" class="num" :value="l.h.toString" @change="setLayer(s, src, _.copy(h = Ev.intOr(event, l.h).max(1)))">
                <input type="number" class="num" :value="l.z.toString" @change="setLayer(s, src, _.copy(z = Ev.intOr(event, l.z)))">
                <input type="number" class="num" :value="l.rotation.toString" @change="setLayer(s, src, _.copy(rotation = Ev.numOr(event, l.rotation)))">
              </span>
            </div>
          </template>
        </div>
      </template>

      <template v-if='s.tab.mapC(_ == "outputs")'>
        <div class="muted small">合成した映像を、送り先ごとの解像度・フレームレートに縮めて符号化します. 送り先ごとに開始・停止できます</div>
        <div v-for="(o, i) in s.outs" class="card">
          <div class="row">
            <span class="kind">{{ o.kind.toUpperCase }}</span>
            <input type="text" class="grow" placeholder="名前(なくてもよい)" :value="o.name" @change="setOut(s, i, _.copy(name = Ev.value(event)))">
            <label class="small" title="「すべて開始」で配信する"><input type="checkbox" :checked="o.enabled" @change="setOut(s, i, _.copy(enabled = Ev.checked(event)))"> すべて開始で使う</label>
            <button class="icon" title="削除" @click='Dialogs.confirm("送り先の削除", "この送り先を削除します. 配信中なら止まります.", "削除")(removeOut(s, i))'>×</button>
          </div>
          <div class="row">
            <input type="text" class="grow mono" :value="o.url" @change="setOut(s, i, _.copy(url = Ev.value(event)))">
            <input type="password" class="mono key" :placeholder='if (o.kind == "rtmp") "ストリームキー" else "トークン"' :value="o.key" @change="setOut(s, i, _.copy(key = Ev.value(event)))">
          </div>
          <div class="row wrap small">
            <select @change="setOutSize(s, i, event)">
              <option v-for="z in sizeOptions(o.width, o.height, true)" :value="sizeKey(z._1, z._2)" :selected="z == (o.width, o.height)">{{ sizeLabel(z._1, z._2) }}</option>
            </select>
            <select @change="setOut(s, i, _.copy(fps = Ev.int(event)))">
              <option v-for="f in rateOptions(o.fps, true)" :value="f.toString" :selected="f == o.fps">{{ rateLabel(f) }}</option>
            </select>
            <span>映像</span><input type="number" class="num" :value="o.kbps.toString" @change="setOut(s, i, _.copy(kbps = Ev.intOr(event, o.kbps).max(100)))"><span>kbps</span>
            <span>音声</span>
            <select @change="setOut(s, i, _.copy(akbps = Ev.int(event)))">
              <option v-for="a in audioRates" :value="a.toString" :selected="a == o.akbps">{{ a }} kbps</option>
            </select>
          </div>
          <div v-if='o.kind == "rtmp"' class="row small" title="tsumami-server に送るときの、配信の状態を読む URL(https://<サーバー>/whip/<ストリーム名>/status). パネル「配信の状態」に出します">
            <span>状態の URL</span>
            <input type="text" class="grow mono" placeholder="なくてもよい(tsumami-server なら https://…/whip/<名前>/status)" :value="o.statusUrl" @change="setOut(s, i, _.copy(statusUrl = Ev.value(event)))">
          </div>
        </div>
        <div class="row">
          <button @click='addOut(s, "whip")'>＋ WHIP</button>
          <button @click='addOut(s, "rtmp")'>＋ RTMP</button>
        </div>
      </template>

      <template v-if='s.tab.mapC(_ == "canvas")'>
        <div class="row">
          <span class="lbl">解像度</span>
          <select @change="setCanvasSize(s, event)">
            <option v-for="z in s.width.mapC(w => sizeOptions(w, s.height.v, false))" :value="sizeKey(z._1, z._2)" :selected="z == (s.width.v, s.height.v)">{{ sizeLabel(z._1, z._2) }}</option>
          </select>
        </div>
        <div class="row">
          <span class="lbl">フレームレート</span>
          <select @change="setCanvasFps(s, event)">
            <option v-for="f in s.fps.mapC(f => rateOptions(f, false))" :value="f.toString" :selected="f == s.fps.v">{{ rateLabel(f) }}</option>
          </select>
        </div>
        <div class="row">
          <span class="lbl">切り替え</span>
          <select @change="setKind(s, event)">
            <option value="fade" :selected='s.kind.v == "fade"'>フェード</option>
            <option value="cut" :selected='s.kind.v == "cut"'>カット</option>
          </select>
          <input v-if='s.kind.mapC(_ == "fade")' type="number" class="num" min="0" max="3000" step="50" :value="s.transition" @change="setTransition(s, event)">
          <span v-if='s.kind.mapC(_ == "fade")' class="small muted">ミリ秒(0 ですぐ切り替える)</span>
        </div>
        <label class="small"><input type="checkbox" :checked="s.studio" @change="setStudio(s, Ev.checked(event))"> 次のシーン方式: シーンを選ぶと「次のシーン」として小さく映し、「切り替え」({{ takeKey }})で本番に出す</label>
        <div class="muted small">合成は 1 回だけ行い、送り先ごとに縮めて符号化します. 送り先の解像度・フレームレートは合成より大きくしないでください</div>
      </template>
    </div>
  </div>
</template>
