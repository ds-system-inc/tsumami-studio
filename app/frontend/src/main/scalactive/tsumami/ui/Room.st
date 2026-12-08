<script lang="scala">
import scala.scalajs.js
import tsumami.tauri.Tauri
import Tauri.given
import tsumami.store.*

// ルーム(参加・退出・参加者と回線の様子)
case class State(
    room: RV[String] = RV("main"),
    busy: RV[Boolean] = RV(false),
    /** 回線の詳しい様子(グラフ)を開いている相手 */
    open: RV[Set[String]] = RV(Set.empty)
)

def initState() = State()

def toggle(s: State, uid: String): Unit = s.open := (if (s.open.v(uid)) s.open.v - uid else s.open.v + uid)

/** 信号の色: つながっていれば回線品質、そうでなければ接続の状態 */
def dotClass(p: PeerRow): String = p.quality.filter(_ => p.state == "connected").map(q => Fmt.level(q.grade)).getOrElse(s"st-${p.state}")

def routeLabel(r: String): String = r match {
  case "lan"    => "LAN"
  case "direct" => "直接"
  case "relay"  => "TURN 中継"
  case _        => ""
}

def routeTitle(r: String): String = r match {
  case "lan"    => "同じ LAN の中でつながっています"
  case "direct" => "インターネット越しに直接(NAT 越え)つながっています"
  case "relay"  => "TURN サーバーの中継でつながっています(遅延が少し増えます)"
  case _        => ""
}

def whyLabel(q: QualityRow): String = q.grade match {
  case "good" => "回線は良好です"
  case "warn" => s"注意: ${q.reasons.mkString("、")}"
  case _      => s"悪い: ${q.reasons.mkString("、")}"
}

/** 受信の様子: 映像のフレームレートと直近 1 分の欠け・再要求、音声の欠けと途切れ */
def recvLabel(q: QualityRow): String = {
  val video = q.video.map { v =>
    val miss = if (v.broken > 0 || v.keyRequests > 0) f"(欠け ${v.broken}%.0f・再要求 ${v.keyRequests}%.0f /分)" else ""
    f"映像 ${v.fps}%.0ffps$miss"
  }
  val audio = q.audioGapPct.map { g =>
    val under = if (q.underruns > 0) f"・途切れ ${q.underruns}%.0f /分" else ""
    f"音声 欠け $g%.1f%%$under"
  }
  val parts = video ++ audio.toList
  if (parts.isEmpty) "" else parts.mkString("受信: ", "、", "")
}

def detailLabel(q: QualityRow): String = {
  def v(x: Option[Double], fmt: Double => String) = x.map(fmt).getOrElse("-")
  s"往復 ${v(q.rttMs, d => f"$d%.0fms")}・ロス ${v(q.lossPct, d => f"$d%.1f%%")}・揺らぎ ${v(q.jitterMs, d => f"$d%.0fms")}" +
    s"・音声の待ち ${v(q.audioDelayMs, d => f"$d%.0fms")}(直近 1 分. 線は往復時間、赤い棒はロス)"
}

def run(s: State, cmd: String, args: js.Object): Unit = if (!s.busy.v) Store.invokeBusy(s.busy, cmd, args)

/** 参加できるか(接続していて、ルーム名がある. ボタンと Enter で同じ条件を使う) */
def canJoin(s: State): Boolean = Store.session.v.connected && s.room.v.trim.nonEmpty

def join(s: State): Unit = if (canJoin(s)) run(s, "session_join", js.Dynamic.literal(room = s.room.v.trim))

/** 待合室の人を入れる / 断る */
def admit(userId: String, accept: Boolean): Unit =
  Tauri.invoke[js.Any]("session_lobby_admit", js.Dynamic.literal(userId = userId, accept = accept)).failed.foreach(Store.error)

def stateLabel(st: String): String = st match {
  case "connected"  => "接続済み"
  case "connecting" => "接続中…"
  case _            => "切断"
}

def rtt(p: PeerRow): String = p.rttMs.fold("")(Fmt.ms)

/** 相手への送信の状況: 帯域推定・送信している量(ファイルを送っていれば内訳)と目標・パケットロス */
def netLabel(p: PeerRow): String = p.net.map { n =>
  val est = n.estimateKbps.map(e => s"推定 ${Fmt.rate(e)} / ").getOrElse("")
  val loss = n.lossPct.filter(_ >= 0.5).map(l => f" ロス $l%.0f%%").getOrElse("")
  val parts =
    if (n.fileKbps >= 1) s"(メディア ${Fmt.rate((n.sendKbps - n.fileKbps).max(0))} / ファイル ${Fmt.rate(n.fileKbps)})" else ""
  s"${est}送信 ${Fmt.rate(n.sendKbps)}$parts(目標 ${Fmt.rate(n.targetKbps)})$loss"
}.getOrElse("")
</script>

<template>
  <div class="panel">
    <h3>ルーム</h3>
    <div v-if="Store.session.mapC(_.lobby.nonEmpty)" class="col lobby">
      <div class="small">参加を待っている人(ホストの承認が要ります)</div>
      <ul class="peers">
        <li v-for="p in Store.session.mapC(_.lobby)">
          <span class="grow col lobby-who">
            <span>{{ p.nickname }} <span v-if="p.friend" class="muted small">(友達)</span></span>
            <span class="mono small muted" :title="p.userId">{{ p.userId }}</span>
          </span>
          <button class="primary small" @click='admit(p.userId, true)'>入れる</button>
          <button class="danger small" @click='admit(p.userId, false)'>断る</button>
        </li>
      </ul>
    </div>
    <template v-if="Store.session.mapC(_.room.nonEmpty)">
      <div class="row">
        <b class="grow">{{ Store.session.mapC(_.room) }}</b>
        <button class="danger" :disabled="s.busy" @click='Dialogs.confirm("ルームの退出", "ルームから出ます. 相手との通話が切れます.", "退出")(run(s, "session_leave", js.Dynamic.literal()))'>退出</button>
      </div>
      <ul class="peers">
        <li v-for="p in Store.session.mapC(_.peers)">
          <span class='dot' :class='dotClass(p)'></span>
          <span class="grow">{{ p.nickname }}</span>
          <span v-for="r in p.quality.map(_.route).filter(_.nonEmpty).toList" class="route-chip" :class="r" :title="routeTitle(r)">{{ routeLabel(r) }}</span>
          <span class="muted small">{{ stateLabel(p.state) }} {{ rtt(p) }}</span>
          <button v-if="Store.friends.mapC(_ => !Store.isFriend(p.userId))" class="icon" title="友達になる" @click='Tauri.fire("friends_offer_peer", js.Dynamic.literal(userId = p.userId)); Store.toast("友達申請を送りました")'>＋</button>
          <button v-if="p.quality.nonEmpty" class="icon" title="回線の詳しい様子(直近 1 分のグラフ)" @click="toggle(s, p.userId)">{{ s.open.mapC(o => if (o(p.userId)) "▴" else "▾") }}</button>
          <span v-if="p.net.nonEmpty" class="muted small net">{{ netLabel(p) }}</span>
          <div v-for='q in p.quality.filter(_ => p.state == "connected").toList' class="peer-q small" :class="Fmt.level(q.grade)">
            <span class="why">{{ whyLabel(q) }}</span>
            <span v-if="recvLabel(q).nonEmpty" class="muted">{{ recvLabel(q) }}</span>
            <template v-if="s.open.mapC(_(p.userId))">
              <canvas class="net-graph" :data-net-graph="p.userId"></canvas>
              <span class="muted">{{ detailLabel(q) }}</span>
            </template>
          </div>
        </li>
      </ul>
      <div v-if="Store.session.mapC(_.waiting)" class="warn">ホストの承認を待っています…</div>
      <div v-if="Store.session.mapC(r => !r.waiting && r.peers.isEmpty)" class="muted">ほかの参加者を待っています</div>
    </template>
    <template v-else>
      <div class="row">
        <input type="text" class="grow" v-model="s.room" @keydown.enter="join(s)">
        <button class="primary" :disabled="Store.session.mapC(!_.connected)" @click="join(s)">参加</button>
      </div>
    </template>
  </div>
</template>
