package tsumami.ui

import org.scalajs.dom
import scala.scalajs.js
import tsumami.store.Store
import tsumami.tauri.Tauri
import tsumami.tauri.Tauri.given

/** 配信の映像の 1 つ(合成の画素. Rust の LayoutItem). crop は左・上・右・下の割合 */
final case class PItem(
    kind: String, id: String, x: Double, y: Double, w: Double, h: Double, rot: Double,
    fw: Double, fh: Double, crop: List[Double], size: Double
) {
  def video: Boolean = kind == "video"
  def key: String = s"$kind:$id"
  def cx: Double = x + w / 2
  def cy: Double = y + h / 2
}

final case class PView(scene: String, width: Double, height: Double, items: List[PItem])

/** 配信の映像のドラッグ操作の計算(純粋な関数). 位置はすべて合成の画素 */
object ProgramMath {
  private def rad(d: Double) = d * math.Pi / 180

  /** 世界の向きの差 (dx, dy) を、回した枠の中の向きに直す */
  def toLocal(dx: Double, dy: Double, rot: Double): (Double, Double) = {
    val (s, c) = (math.sin(rad(rot)), math.cos(rad(rot)))
    (dx * c + dy * s, -dx * s + dy * c)
  }

  def toWorld(lx: Double, ly: Double, rot: Double): (Double, Double) = {
    val (s, c) = (math.sin(rad(rot)), math.cos(rad(rot)))
    (lx * c - ly * s, lx * s + ly * c)
  }

  /** 点 (px, py) が枠の中か(回転も考える) */
  def hit(it: PItem, px: Double, py: Double): Boolean = {
    val (lx, ly) = toLocal(px - it.cx, py - it.cy, it.rot)
    math.abs(lx) <= it.w / 2 && math.abs(ly) <= it.h / 2
  }

  /** いちばん手前で点を含むもの(items は奥から順) */
  def pick(items: List[PItem], px: Double, py: Double): Option[PItem] = items.reverse.find(hit(_, px, py))

  /** つまみの向き(-1・0・1) */
  def dir(h: String): (Int, Int) =
    (if (h.contains("w")) -1 else if (h.contains("e")) 1 else 0, if (h.contains("n")) -1 else if (h.contains("s")) 1 else 0)

  val MinSize = 8.0

  /** 中心を (cx, cy) にした枠 */
  private def centered(it: PItem, cx: Double, cy: Double, w: Double, h: Double): PItem =
    it.copy(x = cx - w / 2, y = cy - h / 2, w = w, h = h)

  /** つまみ h を、世界の向きで (dx, dy) 動かした: 反対側を止めて大きさを変える.
    * 角のつまみは縦横比を保つ(free なら保たない). 辺のつまみはその向きだけ伸ばす */
  def resize(it: PItem, h: String, dx: Double, dy: Double, free: Boolean): PItem = {
    val (sx, sy) = dir(h)
    val (lx, ly) = toLocal(dx, dy, it.rot)
    var nw = if (sx != 0) it.w + sx * lx else it.w
    var nh = if (sy != 0) it.h + sy * ly else it.h
    if (sx != 0 && sy != 0 && !free) {
      val k = math.max(MinSize / math.min(it.w, it.h), (nw / it.w + nh / it.h) / 2)
      nw = it.w * k; nh = it.h * k
    }
    nw = math.max(MinSize, nw); nh = math.max(MinSize, nh)
    moveAnchored(it, sx, sy, nw, nh)
  }

  /** 反対側の辺・角を止めたまま、大きさを (nw, nh) にする */
  private def moveAnchored(it: PItem, sx: Int, sy: Int, nw: Double, nh: Double): PItem = {
    val clx = if (sx != 0) sx * (nw - it.w) / 2 else 0.0
    val cly = if (sy != 0) sy * (nh - it.h) / 2 else 0.0
    val (wx, wy) = toWorld(clx, cly, it.rot)
    centered(it, it.cx + wx, it.cy + wy, nw, nh)
  }

  /** 映像の切り抜き: つまみ h を動かした分だけ、映像の大きさを変えずにその辺を切る・戻す */
  def crop(it: PItem, h: String, dx: Double, dy: Double): PItem = {
    val (sx, sy) = dir(h)
    val (lx, ly) = toLocal(dx, dy, it.rot)
    val List(l0, t0, r0, b0) = it.crop
    // 映像全体の幅・高さ(合成の画素)
    val fullW = it.w / math.max(0.05, 1 - l0 - r0)
    val fullH = it.h / math.max(0.05, 1 - t0 - b0)
    def side(v0: Double, other: Double, delta: Double): Double = math.min(0.95 - other, math.max(0.0, v0 - delta))
    val (l, r) = sx match {
      case -1 => (side(l0, r0, -lx / fullW), r0)
      case 1  => (l0, side(r0, l0, lx / fullW))
      case _  => (l0, r0)
    }
    val (t, b) = sy match {
      case -1 => (side(t0, b0, -ly / fullH), b0)
      case 1  => (t0, side(b0, t0, ly / fullH))
      case _  => (t0, b0)
    }
    val nw = math.max(1.0, fullW * (1 - l - r))
    val nh = math.max(1.0, fullH * (1 - t - b))
    moveAnchored(it, sx, sy, nw, nh).copy(crop = List(l, t, r, b))
  }

  /** 中心のまわりに回す. 角度は start(つかんだ点)から p までの向きの差. snap なら 15 度ごと */
  def rotate(it: PItem, sx: Double, sy: Double, px: Double, py: Double, snap: Boolean): PItem = {
    val a0 = math.atan2(sy - it.cy, sx - it.cx)
    val a1 = math.atan2(py - it.cy, px - it.cx)
    var d = it.rot + (a1 - a0) * 180 / math.Pi
    if (snap) d = math.round(d / 15) * 15.0
    it.copy(rot = ((d % 360) + 360) % 360)
  }

  /** 動かす. 回していない枠は、合成の端・中央に近ければ吸い付ける(th 画素以内) */
  def move(it: PItem, dx: Double, dy: Double, cw: Double, ch: Double, th: Double, snap: Boolean): PItem = {
    // 吸い付く位置: 左(上)の端・右(下)の端・中央
    def snap1(v: Double, size: Double, total: Double): Double =
      if (!snap || it.rot != 0) v
      else List(0.0, total - size, (total - size) / 2).find(c => math.abs(c - v) <= th).getOrElse(v)
    it.copy(x = snap1(it.x + dx, it.w, cw), y = snap1(it.y + dy, it.h, ch))
  }

  /** 元の縦横比・回転なし・切り抜きなしに戻す(幅と中心はそのまま) */
  def reset(it: PItem): PItem =
    if (!it.video || it.fw <= 0 || it.fh <= 0) it
    else centered(it.copy(rot = 0, crop = List(0.0, 0.0, 0.0, 0.0)), it.cx, it.cy, it.w, it.w * it.fh / it.fw)

  /** 重ねる要素の大きさ: 枠を old から now にした分だけ size を変える */
  def overlaySize(old: PItem, now: PItem): Double = old.size * (now.w / math.max(1.0, old.w))
}

/** 配信の映像の上の操作用の層(配信のパネルの「配信の映像」に重ねる).
  * クリックで選び、ドラッグで動かす. 角のつまみで大きさ(Shift で縦横比を保たない)、辺のつまみで伸ばす、
  * Alt を押しながらつまみで切り抜き、上の丸いつまみで回す(Shift で 15 度ごと). ダブルクリックで元に戻す. 矢印キーで 1 画素(Shift で 10) */
final class ProgramEdit(layer: dom.HTMLElement) {
  import ProgramMath.*

  private var view: Option[PView] = None
  private var sel: String = ""
  /** ドラッグ中: (つまみ, つかんだ点, つかんだときのもの, 今のもの) */
  private var drag: Option[(String, (Double, Double), PItem, PItem)] = None
  private var busy = false
  private var pending: Option[(js.Dynamic, Boolean)] = None
  private val box = dom.document.createElement("div").asInstanceOf[dom.HTMLElement]
  box.className = "pe-box"
  layer.appendChild(box)

  def setView(v: Option[PView]): Unit = if (drag.isEmpty) {
    view = v
    v.foreach { pv =>
      // 映像枠の縦横比を合成に合わせる(位置を比例で対応させるため)
      layer.parentElement.style.setProperty("aspect-ratio", s"${pv.width} / ${pv.height}")
    }
    render()
  }

  private def current: Option[PItem] =
    drag.map(_._4).orElse(view.flatMap(_.items.find(_.key == sel)))

  /** マウスの位置(合成の画素) */
  private def at(e: dom.MouseEvent): (Double, Double) = {
    val r = layer.getBoundingClientRect()
    val v = view.get
    ((e.clientX - r.left) * v.width / r.width, (e.clientY - r.top) * v.height / r.height)
  }

  private def scale: Double = view.map(v => layer.getBoundingClientRect().width / v.width).getOrElse(1.0)

  def down(e: dom.MouseEvent): Unit = view.filter(_ => e.button == 0).foreach { v =>
    e.preventDefault()
    val p = at(e)
    val handle = Option(e.target.asInstanceOf[dom.Element].getAttribute("data-h")).getOrElse("")
    val target = if (handle.nonEmpty) current else pick(v.items, p._1, p._2)
    target match {
      case Some(it) =>
        sel = it.key
        val h = if (handle.isEmpty) "move" else if (e.altKey && it.video && handle != "rot") s"crop-$handle" else handle
        drag = Some((h, p, it, it))
      case None => sel = ""
    }
    render()
  }

  def moveTo(e: dom.MouseEvent): Unit = drag.foreach { case (h, (sx, sy), it0, _) =>
    val v = view.get
    val (px, py) = at(e)
    val (dx, dy) = (px - sx, py - sy)
    val it = h match {
      case "move"                    => move(it0, dx, dy, v.width, v.height, 8 / scale, !e.altKey)
      case "rot"                     => rotate(it0, sx, sy, px, py, e.shiftKey)
      case c if c.startsWith("crop-") => crop(it0, c.stripPrefix("crop-"), dx, dy)
      case h =>
        // 重ねる要素は縦横比を保つ(大きさは size の 1 つだけなので)
        val n = resize(it0, h, dx, dy, it0.video && e.shiftKey)
        if (n.video) n else n.copy(size = overlaySize(it0, n))
    }
    drag = Some((h, (sx, sy), it0, it))
    render()
    send(it, save = false)
  }

  def up(): Unit = drag.foreach { case (_, _, it0, it) =>
    drag = None
    if (it != it0) {
      replace(it)
      send(it, save = true)
    }
    render()
  }

  def reset(): Unit = current.filter(_.video).foreach { it =>
    val n = ProgramMath.reset(it)
    replace(n)
    render()
    send(n, save = true)
  }

  def key(e: dom.KeyboardEvent): Unit = current.foreach { it =>
    val d = if (e.shiftKey) 10.0 else 1.0
    val delta = e.key match {
      case "ArrowLeft"  => Some((-d, 0.0))
      case "ArrowRight" => Some((d, 0.0))
      case "ArrowUp"    => Some((0.0, -d))
      case "ArrowDown"  => Some((0.0, d))
      case _            => None
    }
    delta.foreach { (dx, dy) =>
      e.preventDefault()
      val n = it.copy(x = it.x + dx, y = it.y + dy)
      replace(n)
      render()
      send(n, save = true)
    }
    if (e.key == "Escape") { sel = ""; render() }
  }

  def selected: Boolean = sel.nonEmpty

  private def replace(n: PItem): Unit =
    view = view.map(v => v.copy(items = v.items.map(i => if (i.key == n.key) n else i)))

  private def render(): Unit = current match {
    case None => box.style.display = "none"
    case Some(it) =>
      val v = view.get
      def pct(a: Double, b: Double) = s"${a / b * 100}%"
      box.style.display = "block"
      box.style.left = pct(it.x, v.width)
      box.style.top = pct(it.y, v.height)
      box.style.width = pct(it.w, v.width)
      box.style.height = pct(it.h, v.height)
      box.style.transform = s"rotate(${it.rot}deg)"
      val handles = if (it.video) List("nw", "n", "ne", "e", "se", "s", "sw", "w", "rot") else List("nw", "ne", "se", "sw")
      if (box.getAttribute("data-handles") != handles.mkString(",")) {
        box.setAttribute("data-handles", handles.mkString(","))
        box.innerHTML = ""
        handles.foreach { h =>
          val d = dom.document.createElement("div").asInstanceOf[dom.HTMLElement]
          d.className = s"pe-h pe-$h"
          d.setAttribute("data-h", h)
          d.title =
            if (h == "rot") "ドラッグで回す(Shift で 15 度ごと)"
            else if (it.video) "ドラッグで大きさを変える(角は縦横比を保つ. Shift で保たない. Alt で切り抜き)"
            else "ドラッグで大きさを変える"
          box.appendChild(d)
        }
      }
  }

  /** Rust に送る. 送っている間に来た分は最後の 1 つだけ送る(保存は必ず送る) */
  private def send(it: PItem, save: Boolean): Unit = view.foreach { v =>
    val item =
      if (it.video)
        js.Dynamic.literal(
          kind = "video", source = it.id, x = math.round(it.x).toInt, y = math.round(it.y).toInt,
          w = math.max(1, math.round(it.w).toInt), h = math.max(1, math.round(it.h).toInt),
          rotation = it.rot, crop = js.Array(it.crop*)
        )
      else js.Dynamic.literal(kind = "overlay", id = it.id, x = it.x / v.width, y = it.y / v.height, size = it.size)
    val args = js.Dynamic.literal(scene = v.scene, item = item, save = save)
    if (busy) pending = Some((args, save || pending.exists(_._2)))
    else run(args)
  }

  private def run(args: js.Dynamic): Unit = {
    busy = true
    Tauri.invoke[js.Any]("broadcast_transform", args.asInstanceOf[js.Object]).onComplete { r =>
      busy = false
      r.failed.foreach(Store.error)
      pending.foreach { (a, save) =>
        pending = None
        a.save = save
        run(a)
      }
    }
  }
}

object ProgramEdit {
  def item(d: js.Dynamic): PItem = {
    def n(v: js.Any) = Fmt.num(v).getOrElse(0.0)
    PItem(
      Fmt.str(d.kind), Fmt.str(d.id), n(d.x), n(d.y), n(d.w), n(d.h), n(d.rotation), n(d.fw), n(d.fh),
      Fmt.arr(d.crop).map(c => n(c.asInstanceOf[js.Any])).padTo(4, 0.0).take(4), n(d.size)
    )
  }

  def view(d: js.Dynamic): Option[PView] =
    if (d == null || js.isUndefined(d)) None
    else Some(PView(Fmt.str(d.scene), Fmt.num(d.width).getOrElse(1.0), Fmt.num(d.height).getOrElse(1.0), Fmt.arr(d.items).map(item)))
}
