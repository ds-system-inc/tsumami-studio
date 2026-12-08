<script lang="scala">
import scala.scalajs.js
import org.scalajs.dom
import tsumami.tauri.Tauri
import Tauri.given
import tsumami.store.*

// 視聴者コメント(Lounge の配信画面のチャット). 「テロップ」で配信の映像にテロップとして一定時間出す.
// 読むのはアプリ(Rust)が裏で続ける. このパネルは見えている間だけ 1 秒ごとに一覧を読む
case class CComment(cid: Double, name: String, body: String, at: String)

case class State(
    comments: RV[List[CComment]] = RV(Nil),
    status: RV[String] = RV(""),
    connected: RV[Boolean] = RV(false),
    hasKey: RV[Boolean] = RV(false),
    edit: RV[Boolean] = RV(false),
    url: RV[String] = RV(""),
    stream: RV[String] = RV(""),
    key: RV[String] = RV(""),
    secs: RV[String] = RV("8"),
    loaded: RV[Boolean] = RV(false),
    subs: Subs = Subs()
)

def initState() = State()

def mounted(s: State): Unit = {
  poll(s)
  s.subs.every(1000, "comments")(poll(s))
}

def unmounted(s: State): Unit = s.subs.close()

def poll(s: State): Unit =
  Tauri.invoke[js.Dynamic]("comments_view").foreach { v =>
    val list = Fmt.arr(v.comments).map(c => CComment(Fmt.num(c.id).getOrElse(0.0), Fmt.str(c.name), Fmt.str(c.body), Fmt.str(c.at)))
    if (list != s.comments.v) {
      Scroll.follow(".comments-log")(s.comments := list)
    }
    if (Fmt.str(v.status) != s.status.v) s.status := Fmt.str(v.status)
    if (Fmt.bool(v.connected) != s.connected.v) s.connected := Fmt.bool(v.connected)
    if (Fmt.bool(v.has_key) != s.hasKey.v) s.hasKey := Fmt.bool(v.has_key)
    // 設定の欄は、初めて読んだときだけ埋める(書いている途中を上書きしない)
    if (!s.loaded.v) {
      s.loaded := true
      s.url := Fmt.str(v.url)
      s.stream := Fmt.str(v.stream)
      s.secs := Fmt.num(v.telop_sec).fold("8")(_.toInt.toString)
      if (s.url.v.isEmpty || s.stream.v.isEmpty || !s.hasKey.v) s.edit := true
    }
  }

def save(s: State, forgetKey: Boolean): Unit = {
  val secs = s.secs.v.trim.toIntOption.getOrElse(8)
  Tauri
    .invoke[js.Any]("comments_set", js.Dynamic.literal(url = s.url.v, stream = s.stream.v, key = s.key.v, forgetKey = forgetKey, telopSec = secs))
    .onComplete { r =>
      r.failed.foreach(Store.error)
      if (r.isSuccess) {
        s.key := ""
        if (!forgetKey) s.edit := false
      }
      poll(s)
    }
}

def telop(c: CComment): Unit =
  Tauri.invoke[js.Any]("comments_telop", js.Dynamic.literal(id = c.cid)).failed.foreach(Store.error)

def clearTelop(): Unit = Tauri.fire("comments_telop_clear", js.Dynamic.literal())

/** 書いた時刻(この PC の時刻で 時:分) */
def time(at: String): String =
  if (at.isEmpty) ""
  else {
    val d = new js.Date(at)
    if (d.getTime().isNaN) "" else f"${d.getHours().toInt}%02d:${d.getMinutes().toInt}%02d"
  }
</script>

<template>
  <div class="panel">
    <div class="row">
      <h3 class="grow">視聴者コメント</h3>
      <button class="icon" title="テロップを消す" @click="clearTelop()">⌫</button>
      <button class="icon" title="設定" @click="s.edit := !s.edit.v">⚙</button>
    </div>
    <div class="small" :class='if (s.connected.v) "muted" else "warn"'>{{ s.status }}</div>
    <div v-if="s.edit" class="col">
      <input type="text" placeholder="Lounge の URL(https://…)" v-model="s.url" @keydown.enter="save(s, false)">
      <input type="text" placeholder="配信の名前(例 main)" v-model="s.stream" @keydown.enter="save(s, false)">
      <input type="password" :placeholder='if (s.hasKey.v) "アプリ用の鍵(保存済み. 変えるときだけ貼る)" else "アプリ用の鍵(onk_…)"' v-model="s.key" @keydown.enter="save(s, false)">
      <div class="row">
        <span class="small">テロップを出す時間</span>
        <input type="number" min="1" max="120" class="num" v-model="s.secs" @keydown.enter="save(s, false)">
        <span class="small">秒</span>
      </div>
      <div class="row">
        <button class="primary" @click="save(s, false)">保存</button>
        <button v-if="s.hasKey" @click="save(s, true)">鍵を消す</button>
      </div>
      <div class="muted small">鍵は Lounge の配信画面で、配信ごとに発行します. このパソコンのデータフォルダに保存し、画面・ログには出しません.</div>
    </div>
    <div class="comments-log">
      <div v-for="c in s.comments" class="comment row">
        <div class="grow">
          <span class="muted small mono">{{ time(c.at) }}</span>
          <b class="small">{{ c.name }}</b>
          <div class="comment-body">{{ c.body }}</div>
        </div>
        <button class="small" title="名前と本文を配信の映像にテロップで出す" @click="telop(c)">テロップ</button>
      </div>
      <div v-if="s.comments.mapC(_.isEmpty)" class="muted small">まだコメントはありません</div>
    </div>
  </div>
</template>
