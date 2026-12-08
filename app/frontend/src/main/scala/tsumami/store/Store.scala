package tsumami.store

import io.github.ondeoma.scalactive.components.ComponentManager.*
import org.scalajs.dom
import scala.scalajs.js
import tsumami.tauri.Tauri
import tsumami.tauri.Tauri.given
import tsumami.ui.Fmt

/** 相手の情報 */
case class PeerRow(
    userId: String,
    nickname: String,
    state: String,
    rttMs: Option[Double],
    net: Option[NetRow],
    channels: List[ChannelRow],
    quality: Option[QualityRow] = None
)

/** 相手との回線品質. grade は good / warn / bad、route は lan / direct / relay(分からなければ空) */
case class QualityRow(
    grade: String,
    reasons: List[String],
    route: String,
    rttMs: Option[Double],
    lossPct: Option[Double],
    jitterMs: Option[Double],
    video: List[VideoRecvRow],
    audioGapPct: Option[Double],
    underruns: Double,
    audioDelayMs: Option[Double],
    rttHist: List[Option[Double]],
    lossHist: List[Option[Double]]
)

/** 相手の映像 1 チャネルの受信(フレームレートと、直近 1 分の欠け・キーフレームの要求) */
case class VideoRecvRow(channel: Int, fps: Double, broken: Double, keyRequests: Double)

/** 相手への送信の状況(帯域推定・回線の目標・実際に送っている量・パケットロス) */
case class NetRow(estimateKbps: Option[Double], targetKbps: Double, sendKbps: Double, fileKbps: Double, lossPct: Option[Double])

/** チャネルの情報(自分 / 相手) */
case class ChannelRow(id: Int, kind: String, label: String, mid: String, source: String)

/** ミキサーの 1 チャネル. voice は声のチャネル(自分・相手のマイク)、tbChannel は相手のトークバックのチャネル */
case class StripRow(
    key: String,
    label: String,
    settings: js.Dynamic,
    delayMs: Option[Double],
    mic: Boolean,
    voice: Boolean = false,
    tbChannel: Boolean = false
) {
  def isLocal: Boolean = key.startsWith("local:")
}

case class RecFile(name: String, path: String, size: Double)
case class RecSession(dir: String, name: String, files: List[RecFile], startedUs: Double, markers: List[MarkerRow])
/** 収録のマーカー(時刻は共通時刻のマイクロ秒) */
case class MarkerRow(id: String, timeUs: Double, name: String, by: String)
object MarkerRow {
  def of(m: js.Dynamic): MarkerRow =
    MarkerRow(m.id.asInstanceOf[String], m.time_us.asInstanceOf[Double], m.name.asInstanceOf[String], m.by.asInstanceOf[String])
}
case class TransferRow(id: String, name: String, peer: String, direction: String, size: Double, done: Double, state: String)

/** ホストの招待リンク(「インターネット」「LAN」, リンク) */
case class InviteRow(label: String, link: String)

/** 自動のポート開放の状態. state は trying / ok / failed / off */
case class PortmapRow(state: String, method: String, external: String, message: String)

case class HostRow(port: Int, invites: List[InviteRow], portmap: PortmapRow)

/** 待合室で承認を待っている人(ホストのとき) */
case class LobbyRow(userId: String, nickname: String, friend: Boolean)

case class SessionRow(
    connected: Boolean,
    serverUrl: String,
    room: String,
    host: Option[HostRow],
    peers: List[PeerRow],
    locals: List[ChannelRow],
    lobby: List[LobbyRow] = Nil,
    waiting: Boolean = false,
    lobbyEnabled: Boolean = true,
    lobbyFriends: Boolean = true
)

object SessionRow {
  val empty: SessionRow = SessionRow(false, "", "", None, Nil, Nil)
}

/** TURN の設定 */
case class TurnRow(url: String, username: String, credential: String, secret: String, relayOnly: Boolean, share: Boolean)

/** アプリ全体の状態. Rust からのイベントで更新する(コンポーネントの外に置くので、ずっと残る) */
object Store {
  val userId: RV[String] = RV("")
  val nickname: RV[String] = RV("")
  val version: RV[String] = RV("")
  /** 開発用のビルドか(テスト映像・テスト音のボタンを出す) */
  val dev: RV[Boolean] = RV(false)
  val serverUrl: RV[String] = RV("")
  val turn: RV[TurnRow] = RV(TurnRow("", "", "", "", false, false))
  val session: RV[SessionRow] = RV(SessionRow.empty)
  val strips: RV[List[StripRow]] = RV(Nil)
  val toasts: RVList[String] = RVList(Nil)
  /** チャットの発言(`HH:MM 名前: 本文`. 時刻は届いたとき) */
  val chat: RVList[String] = RVList(Nil)
  /** どれかのチャネルが SOLO(モニターには SOLO のチャネルだけが流れる) */
  val soloActive: RV[Boolean] = RV(false)
  /** エフェクトの一覧を描き直すための番号 */
  val fxTick: RV[Int] = RV(0)
  /** 収録中か(収録を始めた時刻, 自分の時計のミリ秒) */
  val recordingSince: RV[Option[Double]] = RV(None)
  val recordings: RV[List[RecSession]] = RV(Nil)
  val transfers: RV[List[TransferRow]] = RV(Nil)
  /** 友達: (ID, ニックネーム, オンラインか) */
  val friends: RV[List[(String, String, Boolean)]] = RV(Nil)
  /** 届いた友達申請: (ID, ニックネーム) */
  val friendRequests: RV[List[(String, String)]] = RV(Nil)
  /** 相手からの全員の収録の誘い(始めた人のニックネーム). 自分の分も録るかを聞く */
  val recordInvite: RV[List[String]] = RV(Nil)
  /** 呼び出し: (ID, ニックネーム, ルーム) */
  val incomingCall: RV[List[(String, String, String)]] = RV(Nil)

  /** メーターの最新の値(canvas に直接描く. リアクティブにはしない) */
  var levels: js.Dynamic = js.Dynamic.literal()

  private var stripsSig = ""

  /** 一度に出すトーストの数. 超えたら古いものから消す(知らせが続けて届いても画面を埋めない) */
  private val maxToasts = 5
  /** 先に消したトーストの数(その分の時間切れは何もしない. 時間切れは古い順に来る) */
  private var droppedToasts = 0

  def toast(msg: String): Unit = {
    if (toasts.v.size >= maxToasts) { toasts.rm(0); droppedToasts += 1 }
    toasts.add(msg)
    dom.window.setTimeout(() => if (droppedToasts > 0) droppedToasts -= 1 else if (toasts.v.nonEmpty) toasts.rm(0), 4000)
  }

  /** 映像・音声の出どころ(`local:<ID>` / `peer:<ユーザー>:<ID>`)と表示名(「自分 / 名前」「相手 / 名前」)、自分のチャネルの ID.
    * kind でチャネルの種類を絞る */
  def sources(ses: SessionRow, kind: String => Boolean = _ => true): List[(String, String, Option[Int])] =
    ses.locals.filter(c => kind(c.kind)).map(c => (s"local:${c.id}", s"自分 / ${c.label}", Some(c.id))) ++
      ses.peers.flatMap(p => p.channels.filter(c => kind(c.kind)).map(c => (s"peer:${p.userId}:${c.id}", s"${p.nickname} / ${c.label}", None)))

  def sourceLabel(src: String): String = sources(session.v).find(_._1 == src).map(_._2).getOrElse(src)

  /** チャットに残す行の数(古いものから消す) */
  private val maxChat = 500

  private def addChat(line: String): Unit = tsumami.ui.Scroll.follow(".chat-log") {
    chat.add(line)
    while (chat.v.size > maxChat) chat.rm(0)
  }

  /** 収録のフォルダを OS のファイル管理で開く(空なら収録の置き場) */
  def openFolder(path: String = ""): Unit =
    Tauri.fire("record_open", if (path.isEmpty) js.Dynamic.literal() else js.Dynamic.literal(path = path))

  /** コマンドを呼ぶ間 busy を立てる(ボタンを二度押しさせない). 失敗はトーストに出す */
  def invokeBusy(busy: RV[Boolean], cmd: String, args: js.Object): Unit = {
    busy := true
    Tauri.invoke[js.Any](cmd, args).onComplete { r =>
      busy := false
      r.failed.foreach(error)
    }
  }

  /** 失敗をトーストで出し、アプリのログにも残す(トーストが消えたあとでも原因を追えるように) */
  def error(e: Throwable): Unit = {
    val m = Tauri.errorMessage(e)
    toast(m)
    Tauri.fire("ui_log", js.Dynamic.literal(level = "warn", msg = m))
  }

  /** 文字列をクリップボードにコピーする(使えなければ選択してコピーする) */
  def copy(text: String, done: String = "コピーしました"): Unit = {
    val clip = dom.window.navigator.asInstanceOf[js.Dynamic].clipboard
    def fallback(): Unit = {
      val ta = dom.document.createElement("textarea").asInstanceOf[dom.html.TextArea]
      ta.value = text
      dom.document.body.appendChild(ta)
      ta.select()
      val ok = dom.document.asInstanceOf[js.Dynamic].execCommand("copy").asInstanceOf[Boolean]
      dom.document.body.removeChild(ta)
      toast(if (ok) done else "コピーできませんでした")
    }
    if (js.isUndefined(clip) || clip == null) fallback()
    else
      clip.writeText(text).asInstanceOf[js.Promise[Unit]].toFuture.onComplete {
        case scala.util.Success(_) => toast(done)
        case scala.util.Failure(_) => fallback()
      }
  }

  private def opt[A](v: js.Any): Option[A] =
    if (v == null || js.isUndefined(v)) None else Some(v.asInstanceOf[A])

  private def channelRow(c: js.Dynamic): ChannelRow = {
    val src = c.source.selectDynamic("type").asInstanceOf[String]
    ChannelRow(c.id.asInstanceOf[Int], c.kind.asInstanceOf[String], c.label.asInstanceOf[String], c.mid.asInstanceOf[String], src)
  }

  private def qualityRow(q: js.Dynamic): QualityRow = {
    def hist(v: js.Any): List[Option[Double]] = opt[js.Array[js.Any]](v).map(_.toList.map(x => opt[Double](x))).getOrElse(Nil)
    QualityRow(
      q.grade.asInstanceOf[String],
      q.reasons.asInstanceOf[js.Array[String]].toList,
      opt[String](q.route).getOrElse(""),
      opt[Double](q.rtt_ms),
      opt[Double](q.loss_pct),
      opt[Double](q.jitter_ms),
      q.video.asInstanceOf[js.Array[js.Dynamic]].toList.map(v =>
        VideoRecvRow(v.channel.asInstanceOf[Int], v.fps.asInstanceOf[Double], v.broken.asInstanceOf[Double], v.key_requests.asInstanceOf[Double])
      ),
      opt[Double](q.audio_gap_pct),
      q.underruns.asInstanceOf[Double],
      opt[Double](q.audio_delay_ms),
      hist(q.rtt_hist),
      hist(q.loss_hist)
    )
  }

  def applySession(v: js.Dynamic): Unit = {
    val peers = v.peers.asInstanceOf[js.Array[js.Dynamic]].toList.map { p =>
      PeerRow(
        p.user_id.asInstanceOf[String],
        p.nickname.asInstanceOf[String],
        p.state.asInstanceOf[String],
        opt[Double](p.rtt_ms),
        opt[js.Dynamic](p.net).map(n =>
          NetRow(
            opt[Double](n.estimate_kbps),
            n.target_kbps.asInstanceOf[Double],
            n.send_kbps.asInstanceOf[Double],
            opt[Double](n.file_kbps).getOrElse(0.0),
            opt[Double](n.loss_pct)
          )
        ),
        p.channels.asInstanceOf[js.Array[js.Dynamic]].toList.map(channelRow),
        opt[js.Dynamic](p.quality).map(qualityRow)
      )
    }
    val host = opt[js.Dynamic](v.host).map { h =>
      val pm = h.portmap
      HostRow(
        h.port.asInstanceOf[Int],
        h.invites.asInstanceOf[js.Array[js.Dynamic]].toList.map(i => InviteRow(i.label.asInstanceOf[String], i.link.asInstanceOf[String])),
        PortmapRow(
          pm.state.asInstanceOf[String],
          opt[String](pm.method).getOrElse(""),
          opt[String](pm.external).getOrElse(""),
          opt[String](pm.message).getOrElse("")
        )
      )
    }
    val row = SessionRow(
      v.connected.asInstanceOf[Boolean],
      opt[String](v.server_url).getOrElse(""),
      opt[String](v.room).getOrElse(""),
      host,
      peers,
      v.locals.asInstanceOf[js.Array[js.Dynamic]].toList.map(channelRow),
      opt[js.Array[js.Dynamic]](v.lobby).map(_.toList).getOrElse(Nil).map(l =>
        LobbyRow(l.user_id.asInstanceOf[String], l.nickname.asInstanceOf[String], isOn(l.friend))
      ),
      isOn(v.waiting),
      opt[js.Dynamic](v.lobby_settings).forall(l => isOn(l.enabled)),
      opt[js.Dynamic](v.lobby_settings).forall(l => isOn(l.friends))
    )
    if (row != session.v) session := row
  }

  private def isOn(v: js.Dynamic): Boolean = Fmt.bool(v)

  private def applyAudio(v: js.Dynamic): Unit = {
    levels = v.levels
    tsumami.ui.Mix.applyAudio(v)
    val chs = v.channels.asInstanceOf[js.Array[js.Dynamic]]
    val solo = chs.exists(c => isOn(c.settings.solo))
    if (solo != soloActive.v) soloActive := solo
    // ノブ・フェーダーの見た目は描画の更新(requestAnimationFrame)でも合わせるが、ウィンドウが隠れて止まっていても合うように
    tsumami.ui.Controls.sync()
    // 一覧(キー・名前)が変わったときだけ描き直す(スライダーを動かしている間に描き直さないため)
    val sig = chs.map(c => s"${c.key}|${c.label}").mkString(",")
    if (sig != stripsSig) {
      stripsSig = sig
      strips := chs.toList.map(c =>
        StripRow(
          c.key.asInstanceOf[String],
          c.label.asInstanceOf[String],
          c.settings,
          opt[Double](c.delay_ms),
          c.mic.asInstanceOf[Boolean],
          isOn(c.voice),
          isOn(c.talkback_channel)
        )
      )
    }
  }

  /** ミキサーの一覧を Rust の今の設定で描き直す(ショートカットなどで設定を変えたとき) */
  def refreshStrips(): Unit = stripsSig = ""

  /** SOLO をすべて外す */
  def clearSolo(): Unit = {
    strips.v.filter(r => isOn(r.settings.solo)).foreach(r => tsumami.ui.StripOps.set(r.key, "solo", false))
    refreshStrips()
  }

  def applyFriends(v: js.Dynamic): Unit = {
    friends := v.friends.asInstanceOf[js.Array[js.Dynamic]].toList.map(f =>
      (f.user_id.asInstanceOf[String], f.nickname.asInstanceOf[String], f.online.asInstanceOf[Boolean])
    )
    friendRequests := v.pending.asInstanceOf[js.Array[js.Dynamic]].toList.map(p =>
      (p.peer.user_id.asInstanceOf[String], p.peer.nickname.asInstanceOf[String])
    )
  }

  def loadFriends(): Unit = Tauri.invoke[js.Dynamic]("friends_view").foreach(applyFriends)

  def isFriend(uid: String): Boolean = friends.v.exists(_._1 == uid)

  def loadRecordings(): Unit =
    Tauri.invoke[js.Array[js.Dynamic]]("record_list").foreach { arr =>
      recordings := arr.toList.map(d =>
        RecSession(
          d.dir.asInstanceOf[String],
          d.name.asInstanceOf[String],
          d.files.asInstanceOf[js.Array[js.Dynamic]].toList.map(f => RecFile(f.name.asInstanceOf[String], f.path.asInstanceOf[String], f.size.asInstanceOf[Double])),
          d.started_us.asInstanceOf[Double],
          d.markers.asInstanceOf[js.Array[js.Dynamic]].toList.map(MarkerRow.of)
        )
      )
    }

  private def applyInvite(v: js.Dynamic): Unit =
    recordInvite := (if (v == null || js.isUndefined(v)) Nil else List(Fmt.str(v.nickname)))

  /** 全員の収録の誘いに答える(accept なら自分の分も録る) */
  def answerRecord(accept: Boolean): Unit = {
    recordInvite := Nil
    Tauri.invoke[js.Any]("record_answer", js.Dynamic.literal(accept = accept)).failed.foreach(error)
  }

  /** 収録の状態. マーカーの追加・名前の変更でも届くので、始めた時刻は収録中なら変えない.
    * 別ウィンドウで開いたときは、収録を始めた時刻(共通時刻. ずれは時計合わせの分だけ)から数える */
  private def applyRecording(v: js.Dynamic): Unit =
    recordingSince := (if (!v.recording.asInstanceOf[Boolean]) None
                       else recordingSince.v.orElse {
                         val now = js.Date.now()
                         val started = opt[Double](v.started_us).map(_ / 1000).filter(t => t <= now && now - t < 86400000)
                         Some(started.getOrElse(now))
                       })

  /** 自分の発言: 相手に送り、すべてのウィンドウのチャットに足す */
  def sendChat(text: String): Unit = {
    Tauri.fire("chat_send", js.Dynamic.literal(text = text))
    Tauri.emit("chat", js.Dynamic.literal(from = nickname.v, text = text))
  }

  private def applyTransfers(v: js.Array[js.Dynamic]): Unit =
    transfers := v.toList.map(t =>
      TransferRow(
        t.id.asInstanceOf[String],
        t.name.asInstanceOf[String],
        t.peer.asInstanceOf[String],
        t.direction.asInstanceOf[String],
        t.size.asInstanceOf[Double],
        t.done.asInstanceOf[Double],
        t.state.asInstanceOf[String]
      )
    ).sortBy(_.name)

  def init(): Unit = if (Tauri.available) {
    Tauri.invoke[js.Dynamic]("app_info").foreach { i =>
      userId := i.user_id.asInstanceOf[String]
      nickname := i.nickname.asInstanceOf[String]
      version := i.version.asInstanceOf[String]
      dev := Fmt.bool(i.dev)
      serverUrl := i.server_url.asInstanceOf[String]
      opt[js.Dynamic](i.turn).foreach(t =>
        turn := TurnRow(
          t.url.asInstanceOf[String],
          t.username.asInstanceOf[String],
          t.credential.asInstanceOf[String],
          opt[String](t.secret).getOrElse(""),
          t.relay_only.asInstanceOf[Boolean],
          Fmt.bool(t.share)
        )
      )
    }
    Tauri.invoke[js.Dynamic]("session_view").foreach(applySession)
    Tauri.listen[js.Dynamic]("session")(applySession)
    val main = tsumami.ui.Layout.isMain
    // Rust の知らせは主のウィンドウにだけ出す(別ウィンドウのパネルに同じものを重ねて出さない)
    if (main) Tauri.listen[String]("toast")(toast)
    Tauri.listen[js.Dynamic]("chat") { m =>
      val d = new js.Date()
      addChat(f"${d.getHours().toInt}%02d:${d.getMinutes().toInt}%02d ${Fmt.str(m.from)}: ${Fmt.str(m.text)}")
    }
    // チャットの履歴: 別ウィンドウのパネルは開いたときに主のウィンドウからもらう
    if (main) Tauri.listen[js.Any]("chat_history_request")(_ => Tauri.emit("chat_history", js.Array(chat.v*)))
    else {
      // 履歴より先に新しい発言が届いていても、履歴を前に足す(一度だけ)
      var gotHistory = false
      Tauri.listen[js.Array[js.Any]]("chat_history") { h =>
        if (!gotHistory) {
          gotHistory = true
          val now = chat.v.toList
          while (chat.v.nonEmpty) chat.rm(0)
          (h.toList.map(Fmt.str) ++ now).takeRight(maxChat).foreach(chat.add)
        }
      }
      Tauri.emit("chat_history_request", js.Dynamic.literal())
    }
    Tauri.listen[js.Dynamic]("recording")(applyRecording)
    Tauri.invoke[js.Dynamic]("record_status").foreach(applyRecording)
    Tauri.listen[js.Dynamic]("record_invite")(applyInvite)
    Tauri.invoke[js.Dynamic]("record_invite").foreach(applyInvite)
    Tauri.listen[js.Any]("recordings_changed")(_ => loadRecordings())
    Tauri.listen[js.Array[js.Dynamic]]("transfers")(applyTransfers)
    loadRecordings()
    Tauri.listen[js.Dynamic]("friends")(applyFriends)
    Tauri.listen[js.Dynamic]("call") { c =>
      val call = (c.from.user_id.asInstanceOf[String], c.from.nickname.asInstanceOf[String], c.room.asInstanceOf[String])
      incomingCall := List(call)
      // 古い呼び出しは残さない(10 分で消す)
      dom.window.setTimeout(() => if (incomingCall.v.contains(call)) incomingCall := Nil, 600000)
      // 「プロフィール・友達」のパネルを隠していても気づけるように
      if (main) toast(s"${c.from.nickname} から呼び出し(ルーム ${c.room}). 「プロフィール・友達」のパネルで参加できます")
    }
    Tauri.fire("audio_subscribe", js.Dynamic.literal(onEvent = Tauri.channel[js.Dynamic](applyAudio)))
    tsumami.ui.Meters.start()
    tsumami.ui.Prefs.load()
    tsumami.ui.Layout.listen()
    tsumami.ui.Prefs.listenMixerView()
    tsumami.ui.Shortcuts.install()
    tsumami.ui.Mix.init()
  }
}
