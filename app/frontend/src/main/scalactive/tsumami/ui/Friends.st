<script lang="scala">
import scala.scalajs.js
import tsumami.tauri.Tauri
import Tauri.given
import tsumami.store.*

case class State(input: RV[String] = RV(""), invite: RV[String] = RV(""), subs: Subs = Subs())

def initState() = State()

def mounted(s: State): Unit = {
  Store.loadFriends()
  s.subs.listen[js.Dynamic]("invite")(v => s.invite := Fmt.str(v.code))
}

def unmounted(s: State): Unit = s.subs.close()

def run(cmd: String, args: js.Object): Unit = Tauri.invoke[js.Any](cmd, args).failed.foreach(Store.error)

/** 申請・招待コード. 失敗したときは入力を残す(打ち直さなくてよいように) */
def submit(s: State): Unit = {
  val v = s.input.v.trim
  val (cmd, args) =
    if (v.startsWith("tsm_")) ("friends_request", js.Dynamic.literal(userId = v)) else ("friends_use_invite", js.Dynamic.literal(code = v))
  if (v.nonEmpty) Tauri.invoke[js.Any](cmd, args).onComplete {
    case scala.util.Success(_) => if (s.input.v.trim == v) s.input := ""
    case scala.util.Failure(e) => Store.error(e)
  }
}

/** 呼び出しに応じる(参加できたら呼び出しの表示を消す) */
def answer(room: String): Unit =
  Tauri.invoke[js.Any]("session_join", js.Dynamic.literal(room = room)).onComplete {
    case scala.util.Success(_) => Store.incomingCall := Nil
    case scala.util.Failure(e) => Store.error(e)
  }

def call(uid: String): Unit =
  Tauri.invoke[String]("friends_call", js.Dynamic.literal(userId = uid)).onComplete {
    case scala.util.Success(room) => Store.toast(s"呼び出しました(ルーム $room)")
    case scala.util.Failure(e)    => Store.error(e)
  }
</script>

<template>
  <div class="friends">
    <h4>友達</h4>
    <div class="col">
      <div v-for="p in Store.friendRequests" class="request">
        <div class="small"><b>{{ p._2 }}</b> から友達申請</div>
        <div class="row">
          <button class="primary" @click='run("friends_respond", js.Dynamic.literal(userId = p._1, accept = true))'>承認</button>
          <button @click='run("friends_respond", js.Dynamic.literal(userId = p._1, accept = false))'>断る</button>
        </div>
      </div>
      <div v-for="c in Store.incomingCall" class="request">
        <div class="small"><b>{{ c._2 }}</b> から呼び出し(ルーム {{ c._3 }})</div>
        <div class="row">
          <button class="primary" @click="answer(c._3)">参加する</button>
          <button @click="Store.incomingCall := Nil">無視</button>
        </div>
      </div>
      <ul class="peers">
        <li v-for="f in Store.friends">
          <span class='dot' :class='if (f._3) "st-connected" else ""'></span>
          <span class="grow ellipsis">{{ f._2 }}</span>
          <button class="icon" title="呼び出す" :disabled="!f._3" @click="call(f._1)">☎</button>
          <button class="icon" title="友達から外す" @click='Dialogs.confirm("友達から外す", s"${f._2} を友達から外します.", "外す")(run("friends_remove", js.Dynamic.literal(userId = f._1)))'>×</button>
        </li>
      </ul>
      <div v-if="Store.friends.mapC(_.isEmpty)" class="muted small">まだ友達はいません</div>
      <div class="row">
        <input type="text" class="grow mono" placeholder="招待コード / ユーザー ID" v-model="s.input" @keydown.enter="submit(s)">
        <button @click="submit(s)">申請</button>
      </div>
      <div class="row">
        <button class="grow" :disabled="Store.session.mapC(!_.connected)" :title='Store.session.mapC(c => if (c.connected) "友達になるための招待コードを作ります" else "先に「接続」のパネルで補助サーバーかホストに接続してください")' @click='run("friends_invite", js.Dynamic.literal())'>招待コードを作る</button>
      </div>
      <div v-if="s.invite.mapC(_.nonEmpty)" class="row">
        <b class="grow mono invite">{{ s.invite }}</b>
        <button @click="Store.copy(s.invite.v)">コピー</button>
      </div>
    </div>
  </div>
</template>
