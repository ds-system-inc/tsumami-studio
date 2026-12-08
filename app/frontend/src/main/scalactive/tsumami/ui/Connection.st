<script lang="scala">
import scala.scalajs.js
import tsumami.tauri.Tauri
import Tauri.given
import tsumami.store.*

// 接続(補助サーバー・招待リンク・ホスト・TURN)
case class State(
    url: RV[String] = RV(""),
    port: RV[String] = RV("7700"),
    portmap: RV[Boolean] = RV(true),
    link: RV[String] = RV(""),
    turnUrl: RV[String] = RV(""),
    turnUser: RV[String] = RV(""),
    turnPass: RV[String] = RV(""),
    turnSecret: RV[String] = RV(""),
    turnOnly: RV[Boolean] = RV(false),
    turnShare: RV[Boolean] = RV(false),
    showTurn: RV[Boolean] = RV(false),
    busy: RV[Boolean] = RV(false)
)

def initState() = State()

def mounted(s: State): Unit = {
  // 前回つないだ URL とニックネームを入れておく
  watch(Store.serverUrl, immediate = true) { (u, _) => if (s.url.v.isEmpty) s.url := (if (u.isEmpty) "ws://127.0.0.1:7700/ws" else u) }
  watch(Store.turn, immediate = true) { (t, _) =>
    s.turnUrl := t.url; s.turnUser := t.username; s.turnPass := t.credential; s.turnSecret := t.secret
    s.turnOnly := t.relayOnly; s.turnShare := t.share
  }
}


/** 招待リンクで参加する(毎回チェックする設定なら、先に参加前のチェックの画面を出す) */
def joinLink(s: State): Unit = {
  val link = s.link.v.trim
  if (link.nonEmpty) tsumami.ui.Check.joinLink(link)(run(s, "session_join_link", js.Dynamic.literal(link = link)))
}

def saveTurn(s: State): Unit = {
  val t = js.Dynamic.literal(
    url = s.turnUrl.v,
    username = s.turnUser.v,
    credential = s.turnPass.v,
    secret = s.turnSecret.v,
    relay_only = s.turnOnly.v,
    share = s.turnShare.v
  )
  Tauri.invoke[js.Any]("set_turn", js.Dynamic.literal(turn = t)).onComplete {
    case scala.util.Success(_) =>
      Store.turn := TurnRow(s.turnUrl.v.trim, s.turnUser.v.trim, s.turnPass.v, s.turnSecret.v.trim, s.turnOnly.v, s.turnShare.v)
      Store.toast("TURN の設定を保存しました(次の接続から使います)")
    case scala.util.Failure(e) => Store.error(e)
  }
}

def portmapLabel(h: HostRow): String = h.portmap.state match {
  case "trying" => "ルーターのポートを自動で開放しています…"
  case "ok"     => s"${h.portmap.method} でポート ${h.port} を開放しました(外部 ${h.portmap.external})"
  case "failed" => s"ポートを自動で開放できませんでした. ルーターの設定で、ポート ${h.port}(TCP と UDP)をこの PC に転送してください"
  case _        => s"インターネットから参加してもらうには、ルーターでポート ${h.port}(TCP と UDP)をこの PC に転送してください"
}

/** 待合室の設定を変える(保存する. ホスト中ならすぐ効く) */
def setLobby(enabled: Boolean, friends: Boolean): Unit =
  Tauri.invoke[js.Any]("set_lobby", js.Dynamic.literal(enabled = enabled, friends = friends)).failed.foreach(Store.error)


def run(s: State, cmd: String, args: js.Object): Unit = if (!s.busy.v) Store.invokeBusy(s.busy, cmd, args)

def connect(s: State): Unit = if (s.url.v.trim.nonEmpty) run(s, "session_connect", js.Dynamic.literal(url = s.url.v.trim))

def host(s: State): Unit =
  run(s, "session_host", js.Dynamic.literal(port = s.port.v.toIntOption.filter(p => p > 0 && p < 65536).getOrElse(7700), portmap = s.portmap.v))
</script>

<template>
  <div class="panel">
    <h3>接続</h3>
    <template v-if="Store.session.mapC(_.connected)">
      <div class="col">
        <div class="mono small">{{ Store.session.mapC(_.serverUrl) }}</div>
        <div v-for="h in Store.session.mapC(_.host.toList)" class="col">
          <div class="muted">ホスト中. 参加者に招待リンクを渡してください:</div>
          <div class="row invite-link" v-for="i in h.invites">
            <span class="muted small">{{ i.label }}</span>
            <span class="mono small grow ellipsis" :title="i.link">{{ i.link }}</span>
            <button class="small" @click='Store.copy(i.link, "招待リンクをコピーしました")'>コピー</button>
          </div>
          <div class="small" :class='if (h.portmap.state == "ok") "muted" else "warn"'>{{ portmapLabel(h) }}</div>
          <div v-if="h.portmap.message.nonEmpty" class="muted small">{{ h.portmap.message }}</div>
          <label class="small"><input type="checkbox" :checked="Store.session.mapC(_.lobbyEnabled)" @change="setLobby(Ev.checked(event), Store.session.v.lobbyFriends)"> 待合室を使う(参加しようとした人を、承認してから入れる)</label>
          <label class="small indent" v-if="Store.session.mapC(_.lobbyEnabled)"><input type="checkbox" :checked="Store.session.mapC(_.lobbyFriends)" @change="setLobby(true, Ev.checked(event))"> 友達は承認せずに入れる</label>
        </div>
        <button @click='Dialogs.confirm("切断", "補助サーバーから切断します. ルームにいるなら、相手との通話も切れます.", "切断")(run(s, "session_disconnect", js.Dynamic.literal()))'>切断</button>
      </div>
    </template>
    <template v-else>
      <div class="col">
        <label class="muted">補助サーバー / ホストの URL</label>
        <div class="row">
          <input type="text" class="grow mono" v-model="s.url" @keydown.enter="connect(s)">
          <button class="primary" :disabled="s.busy" @click="connect(s)">接続</button>
        </div>
        <label class="muted">招待リンクで参加</label>
        <div class="row">
          <input type="text" class="grow mono" placeholder="tsumami://join?..." v-model="s.link" @keydown.enter="joinLink(s)">
          <button class="primary" :disabled="s.busy" @click="joinLink(s)">参加</button>
        </div>
        <button class="small" title="マイク・スピーカー・カメラ・回線を、参加する前に確かめる" @click="tsumami.ui.Check.show()">参加前のチェック</button>
        <label class="muted">自分がホストになる</label>
        <div class="row">
          <input type="number" class="grow" min="1" max="65535" v-model="s.port" @keydown.enter="host(s)">
          <button :disabled="s.busy" @click="host(s)">ホスト開始</button>
        </div>
        <label class="small"><input type="checkbox" v-model="s.portmap"> ルーターのポートを自動で開放する(UPnP / NAT-PMP / PCP)</label>
        <label class="small"><input type="checkbox" :checked="Store.session.mapC(_.lobbyEnabled)" @change="setLobby(Ev.checked(event), Store.session.v.lobbyFriends)"> 待合室を使う(参加しようとした人を、承認してから入れる)</label>
        <label class="small indent" v-if="Store.session.mapC(_.lobbyEnabled)"><input type="checkbox" :checked="Store.session.mapC(_.lobbyFriends)" @change="setLobby(true, Ev.checked(event))"> 友達は承認せずに入れる</label>
      </div>
    </template>
    <div class="col">
      <button class="small link" @click="s.showTurn := !s.showTurn.v">TURN サーバー {{ Store.turn.mapC(t => if (t.url.nonEmpty) "(設定済み)" else "(なし)") }}</button>
      <template v-if="s.showTurn">
        <input type="text" class="mono" placeholder="turn:ホスト:3478 / turns:ホスト:5349" v-model="s.turnUrl">
        <div class="row">
          <input type="text" class="grow" placeholder="ユーザー名" v-model="s.turnUser">
          <input type="password" class="grow" placeholder="パスワード" v-model="s.turnPass">
        </div>
        <input type="password" placeholder="共有の秘密(REST API. 使うならユーザー名・パスワードは不要)" v-model="s.turnSecret">
        <label class="small"><input type="checkbox" v-model="s.turnOnly"> TURN だけを使う(相手に IP アドレスを見せない)</label>
        <label class="small"><input type="checkbox" v-model="s.turnShare"> ホストのとき参加者にも使わせる</label>
        <div class="small muted" v-if="s.turnShare">
          共有の秘密を使わないと、パスワードがそのまま参加者に渡ります. 共有の秘密なら、参加者には期限付き(24 時間)の認証情報だけを渡します
        </div>
        <button @click="saveTurn(s)">保存</button>
      </template>
    </div>
  </div>
</template>
