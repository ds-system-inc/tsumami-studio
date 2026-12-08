package tsumami.ui

import io.github.ondeoma.scalactive.components.ComponentManager.*
import org.scalajs.dom
import scala.scalajs.js
import tsumami.store.Store
import tsumami.tauri.Tauri
import tsumami.tauri.Tauri.given

/** 参加前のチェックの画面(`PreCheck`)を開く・閉じる. 画面は主のウィンドウにだけあるので、別ウィンドウのパネルからはイベントで開かせる */
object Check {
  /** 開いているか */
  val open: RV[Boolean] = RV(false)
  /** 参加を待っている招待リンク(なければ空. あれば「参加する」を出す) */
  val link: RV[String] = RV("")
  /** 招待リンクから入るときに、毎回この画面を出す(`profile.json` の `precheck`) */
  val auto: RV[Boolean] = RV(true)

  private var loaded = false

  /** 設定を読む(何度呼んでもよい) */
  def load(): Unit = if (!loaded && Tauri.available) {
    loaded = true
    Tauri.invoke[Boolean]("precheck_settings").foreach(auto := _)
    Tauri.listen[Boolean]("precheck_auto")(auto := _)
  }

  def setAuto(on: Boolean): Unit =
    Tauri.invoke[js.Any]("precheck_set_auto", js.Dynamic.literal(on = on)).onComplete {
      case scala.util.Success(_) => Tauri.emit("precheck_auto", on)
      case scala.util.Failure(e) => Store.error(e)
    }

  /** 開く(どのウィンドウからでも). link は参加を待つ招待リンク */
  def show(link: String = ""): Unit = Tauri.emit("precheck_open", link)

  /** 主のウィンドウ: 開く知らせを受け取る. 起動の前に OS から渡された招待リンクも取りに行く */
  def listen(): Unit = if (Layout.isMain) {
    load()
    Tauri.listen[String]("precheck_open") { l =>
      link := l
      open := true
    }
    Tauri.invoke[js.Any]("precheck_pending").foreach(v => if (js.typeOf(v) == "string") show(v.asInstanceOf[String]))
  }

  /** 招待リンクで参加する. 毎回チェックする設定なら、先にこの画面を出す(参加はこの画面のボタンで) */
  def joinLink(link: String)(join: => Unit): Unit = {
    load()
    if (auto.v) show(link) else join
  }

  /** 招待リンクのホストとルーム(表示用) */
  def describe(link: String): (String, String) = {
    val q = new dom.URLSearchParams(link.dropWhile(_ != '?'))
    (Option(q.get("addr")).getOrElse("?"), Option(q.get("room")).getOrElse("main"))
  }
}

/** ルームのパネルの回線のグラフ. `<canvas class="net-graph" data-net-graph="ユーザー ID">` に、直近 1 分の往復時間(線)とロス(棒)を描く.
  * 描画の更新([[Meters]] の毎フレーム)から呼ぶ
  */
object NetGraph {
  private val nodes = dom.document.getElementsByClassName("net-graph")
  private var drawnSession: AnyRef = null
  private var drawnCount = -1

  def frame(): Unit = {
    // セッションが変わったとき(1 秒ごと)・グラフの数が変わったときだけ描き直す(セッションは変わったときだけ入れ替わる)
    val session = Store.session.v
    if (nodes.length > 0 && ((session ne drawnSession) || nodes.length != drawnCount)) {
      drawnSession = session
      drawnCount = nodes.length
      for (i <- 0 until nodes.length) {
        val c = nodes(i).asInstanceOf[dom.HTMLCanvasElement]
        session.peers.find(_.userId == c.getAttribute("data-net-graph")).flatMap(_.quality).foreach(q => draw(c, q))
      }
    } else if (nodes.length == 0) drawnCount = 0
  }

  /** 往復時間の目盛りの上限(300ms か、それより大きい値) */
  private def rttScale(h: List[Option[Double]]): Double = math.max(300.0, h.flatten.maxOption.getOrElse(0.0) * 1.1)

  private def draw(c: dom.HTMLCanvasElement, q: tsumami.store.QualityRow): Unit = {
    val w = c.clientWidth
    val h = c.clientHeight
    if (c.width != w) c.width = w
    if (c.height != h) c.height = h
    val g = c.getContext("2d").asInstanceOf[dom.CanvasRenderingContext2D]
    g.clearRect(0, 0, w, h)
    val n = 60
    val step = w.toDouble / n
    val off = n - q.rttHist.length
    // ロス(0〜20%)の棒
    g.fillStyle = "rgba(255,95,87,.7)"
    q.lossHist.zipWithIndex.foreach { case (l, i) =>
      l.filter(_ > 0).foreach(v => {
        val bh = math.min(1.0, v / 20.0) * h
        g.fillRect((off + i) * step, h - bh, math.max(1.0, step - 1), bh)
      })
    }
    // 往復時間の注意(150ms)・悪(300ms)の線
    val top = rttScale(q.rttHist)
    g.strokeStyle = "rgba(154,160,171,.35)"
    g.lineWidth = 1
    for (t <- Seq(150.0, 300.0)) {
      val y = h - t / top * h
      g.beginPath(); g.moveTo(0, y); g.lineTo(w, y); g.stroke()
    }
    // 往復時間の線
    g.strokeStyle = "#ffb347"
    g.lineWidth = 1.5
    g.beginPath()
    var pen = false
    q.rttHist.zipWithIndex.foreach { case (r, i) =>
      r match {
        case Some(v) =>
          val x = (off + i + 0.5) * step
          val y = h - math.min(1.0, v / top) * (h - 2) - 1
          if (pen) g.lineTo(x, y) else g.moveTo(x, y)
          pen = true
        case None => pen = false
      }
    }
    g.stroke()
  }
}
