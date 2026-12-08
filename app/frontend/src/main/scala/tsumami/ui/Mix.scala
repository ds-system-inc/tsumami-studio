package tsumami.ui

import io.github.ondeoma.scalactive.components.ComponentManager.*
import org.scalajs.dom
import scala.scalajs.js
import tsumami.store.*
import tsumami.tauri.Tauri
import tsumami.tauri.Tauri.given

/** 配信バスの状態(リミッターとラウドネス. LUFS は無音なら None) */
case class ProgramRow(limiter: Boolean, ceilingDb: Double, reductionDb: Double, momentary: Option[Double], shortTerm: Option[Double], integrated: Option[Double])

/** プロデューサーとして知っている相手のチャネルの今の値 */
case class ProducerRow(allowed: Boolean, gainDb: Double, mute: Boolean)

/** ミキサーまわりの状態と操作: トークバック・ダッキング・配信バス(リミッター・ラウドネス)・プリセット・プロデューサーの操作.
  * 音声の状態(50ms ごと)から、変わったものだけをリアクティブな値に入れる
  */
object Mix {
  /** トークバック中のチャネル(自分の声のチャネル: 送っている. 相手のトークバックのチャネル: 届いている) */
  val talkback: RV[Set[String]] = RV(Set.empty)
  /** 今届いている相手のトークバック(チャネルの名前) */
  val receivingTb: RV[List[String]] = RV(Nil)
  /** ダッキングで下げている量(dB, 1dB 単位. 下げていないチャネルは入らない) */
  val ducking: RV[Map[String, Int]] = RV(Map.empty)
  val program: RV[ProgramRow] = RV(ProgramRow(true, -1, 0, None, None, None))
  /** 目標のラウドネス(LUFS) */
  val target: RV[Double] = RV(-14)
  val producers: RV[Map[String, ProducerRow]] = RV(Map.empty)
  val presets: RV[List[String]] = RV(Nil)
  /** 自分のマイクの操作を許可した相手 */
  val allowed: RV[Set[String]] = RV(Set.empty)

  /** 0.1 単位に丸める(細かい揺れで描き直さないため) */
  private def opt(v: js.Dynamic): Option[Double] = Fmt.num(v).map(x => math.round(x * 10) / 10.0)

  def applyAudio(v: js.Dynamic): Unit = {
    val chs = v.channels.asInstanceOf[js.Array[js.Dynamic]]
    val tb = chs.filter(c => Fmt.bool(c.talkback)).map(_.key.asInstanceOf[String]).toSet
    if (tb != talkback.v) talkback := tb
    val recv = chs
      .filter(c => Fmt.bool(c.talkback_channel) && tb.contains(c.key.asInstanceOf[String]))
      .map(_.label.asInstanceOf[String])
      .toList
    if (recv != receivingTb.v) receivingTb := recv
    val dk = chs.flatMap { c =>
      val d = math.round(c.duck_db.asInstanceOf[Double]).toInt
      if (d < 0) Some(c.key.asInstanceOf[String] -> d) else None
    }.toMap
    if (dk != ducking.v) ducking := dk
    val p = v.program
    if (!js.isUndefined(p)) {
      val row = ProgramRow(
        p.settings.limiter.asInstanceOf[Boolean],
        p.settings.ceiling_db.asInstanceOf[Double],
        math.round(p.reduction_db.asInstanceOf[Double] * 10) / 10.0,
        opt(p.momentary),
        opt(p.short_term),
        opt(p.integrated)
      )
      if (row != program.v) program := row
    }
  }

  def init(): Unit = {
    Tauri.invoke[js.Dynamic]("audio_program_config").foreach(c => target := c.target_lufs.asInstanceOf[Double])
    Tauri.invoke[js.Dictionary[js.Dynamic]]("producer_states").foreach(_.values.foreach(applyProducer))
    Tauri.listen[js.Dynamic]("producer_state")(applyProducer)
    // Rust の側で設定が変わった(プリセットの呼び出し・プロデューサーの操作)
    Tauri.listen[js.Any]("mixer_changed") { _ =>
      Store.refreshStrips()
      Store.fxTick := Store.fxTick.v + 1
    }
    Tauri.listen[js.Any]("producers_changed")(_ => loadAllowed())
    loadPresets()
    loadAllowed()
  }

  // ---- トークバック ----

  def isTalkback(key: String): Boolean = talkback.v.contains(key)

  def setTalkback(key: Option[String], on: Boolean): Unit = {
    val args = js.Dynamic.literal(on = on)
    key.foreach(k => args.key = k)
    Tauri.invoke[js.Any]("audio_talkback", args).failed.foreach(Store.error)
    // 表示はすぐ変える(次の音声の状態で合う)
    val keys = key.map(Set(_)).getOrElse(Store.strips.v.filter(r => r.isLocal && r.voice).map(_.key).toSet)
    talkback := (if (on) talkback.v ++ keys else talkback.v -- keys)
  }

  /** TB のボタン: 押すと始まり、短く押したら(0.4 秒未満)そのまま続ける. 長く押したら離したときに止める
    * (ボタンの外で離しても・ウィンドウから外れても). 続いているときに押すと止める */
  def tbDown(row: StripRow): Unit = {
    val wasOn = isTalkback(row.key)
    val downAt = js.Date.now()
    if (!wasOn) setTalkback(Some(row.key), true)
    lazy val up: js.Function1[dom.Event, Unit] = (_: dom.Event) => {
      dom.window.removeEventListener("mouseup", up)
      dom.window.removeEventListener("blur", up)
      if (wasOn || js.Date.now() - downAt > 400) setTalkback(Some(row.key), false)
    }
    dom.window.addEventListener("mouseup", up)
    dom.window.addEventListener("blur", up)
  }

  /** ショートカット: 自分の声のチャネルのどれかがトークバック中なら止め、そうでなければ始める */
  def toggleTalkback(): Unit = {
    val on = !Store.strips.v.exists(r => r.isLocal && isTalkback(r.key))
    setTalkback(None, on)
    Store.toast(if (on) "トークバックを始めました(配信には乗りません)" else "トークバックを止めました")
  }

  private var holding: Option[String] = None

  /** ショートカット(押している間): 押したら始め、同じキーを離したとき・ウィンドウから外れたときに止める */
  def holdTalkback(e: dom.KeyboardEvent): Unit = if (holding.isEmpty) {
    val code = e.asInstanceOf[js.Dynamic].code.asInstanceOf[String]
    holding = Some(code)
    setTalkback(None, true)
    lazy val stop: js.Function1[dom.Event, Unit] = (ev: dom.Event) => {
      val released = ev.`type` == "blur" || ev.asInstanceOf[js.Dynamic].code.asInstanceOf[String] == code
      if (released) {
        holding = None
        setTalkback(None, false)
        dom.window.removeEventListener("keyup", stop)
        dom.window.removeEventListener("blur", stop)
      }
    }
    dom.window.addEventListener("keyup", stop)
    dom.window.addEventListener("blur", stop)
  }

  // ---- ダッキング ----

  def duck(row: StripRow): js.Dynamic = row.settings.duck

  def duckOn(row: StripRow): Boolean = !js.isUndefined(duck(row)) && duck(row).on.asInstanceOf[Boolean]

  def setDuck(row: StripRow, name: String, v: js.Any): Unit = {
    StripOps.update(row)(_.duck.updateDynamic(name)(v))
    if (name == "on") Store.fxTick := Store.fxTick.v + 1
  }

  /** ダッキングの調整(名前, 表示, 最小, 最大, 刻み) */
  val duckParams: List[(String, String, Double, Double, Double)] = List(
    ("depth_db", "深さ dB", -40, 0, 1),
    ("threshold_db", "しきい値", -70, -10, 1),
    ("attack_ms", "アタック", 5, 500, 5),
    ("release_ms", "リリース", 50, 3000, 50)
  )

  def duckLabel(row: StripRow): String = ducking.v.get(row.key).map(d => s"$d dB").getOrElse("")

  // ---- 配信バス ----

  def setProgram(limiter: Boolean, ceiling: Double, tgt: Double): Unit = {
    val c = js.Dynamic.literal(limiter = limiter, ceiling_db = ceiling, target_lufs = tgt)
    Tauri.invoke[js.Dynamic]("audio_program_set", js.Dynamic.literal(config = c)).onComplete {
      case scala.util.Success(r) => target := r.target_lufs.asInstanceOf[Double]
      case scala.util.Failure(e) => Store.error(e)
    }
  }

  def lufs(v: Option[Double]): String = v.map(x => f"$x%.1f").getOrElse("—")

  /** 目標との差で色を付ける: ±1 LU は ok、それより大きいと high(赤)、3 LU 以上小さいと low */
  def lufsClass(v: Option[Double]): String = v match {
    case None                                   => "lufs"
    case Some(x) if x > target.v + 1            => "lufs high"
    case Some(x) if x < target.v - 3            => "lufs low"
    case Some(x) if math.abs(x - target.v) <= 1 => "lufs ok"
    case _                                      => "lufs near"
  }

  // ---- プリセット ----

  def loadPresets(): Unit = Tauri.invoke[js.Array[String]]("mixer_presets").foreach(a => presets := a.toList)

  def savePreset(name: String): Unit =
    Tauri.invoke[js.Any]("mixer_preset_save", js.Dynamic.literal(name = name)).onComplete {
      case scala.util.Success(_) => Store.toast(s"ミキサーの設定「$name」を保存しました"); loadPresets()
      case scala.util.Failure(e) => Store.error(e)
    }

  def loadPreset(name: String): Unit = if (name.nonEmpty)
    Tauri.invoke[Int]("mixer_preset_load", js.Dynamic.literal(name = name)).onComplete {
      case scala.util.Success(n) => Store.toast(s"「$name」を呼び出しました($n チャネル)")
      case scala.util.Failure(e) => Store.error(e)
    }

  def deletePreset(name: String): Unit = if (name.nonEmpty)
    Tauri.invoke[js.Any]("mixer_preset_delete", js.Dynamic.literal(name = name)).onComplete { r =>
      r.failed.foreach(Store.error)
      loadPresets()
    }

  // ---- プロデューサーの操作 ----

  private def applyProducer(v: js.Dynamic): Unit = {
    val row = ProducerRow(v.allowed.asInstanceOf[Boolean], v.gain_db.asInstanceOf[Double], v.mute.asInstanceOf[Boolean])
    val key = v.key.asInstanceOf[String]
    if (!producers.v.get(key).contains(row)) producers := producers.v + (key -> row)
  }

  def producerGain(row: StripRow): String = producers.v.get(row.key).map(_.gainDb.toString).getOrElse("0")
  def producerMute(row: StripRow): Boolean = producers.v.get(row.key).exists(_.mute)
  def producerNote(row: StripRow): String = producers.v.get(row.key) match {
    case None                     => "相手の許可が要ります"
    case Some(p) if !p.allowed    => "許可されていません"
    case Some(p)                  => f"相手の入力 ${p.gainDb}%+.1f dB${if (p.mute) "・送信停止中" else ""}"
  }

  def producerSet(row: StripRow, gain: Option[Double], mute: Option[Boolean]): Unit = {
    val a = js.Dynamic.literal(key = row.key)
    gain.foreach(g => a.gainDb = g)
    mute.foreach(m => a.mute = m)
    Tauri.fire("producer_set", a)
  }

  def loadAllowed(): Unit = Tauri.invoke[js.Array[String]]("producer_allowed").foreach(a => allowed := a.toSet)

  def setAllowed(uid: String, allow: Boolean): Unit =
    Tauri.invoke[js.Any]("producer_set_allowed", js.Dynamic.literal(userId = uid, allow = allow)).onComplete { r =>
      r.failed.foreach(Store.error)
      loadAllowed()
    }

}
