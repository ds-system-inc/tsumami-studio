<script lang="scala">
import scala.scalajs.js
import org.scalajs.dom
import tsumami.tauri.Tauri
import Tauri.given
import tsumami.store.*

case class Item(name: String, duration: Double, looped: Boolean, ok: Boolean)
case class PlayerV(channel: Int, label: String, exclusive: Boolean, items: List[Item], playing: List[Int])

case class State(
    players: RV[List[PlayerV]] = RV(Nil),
    label: RV[String] = RV(""),
    bgm: RV[Boolean] = RV(false),
    subs: Subs = Subs(),
    fade: RV[Boolean] = RV(true)
)

def initState() = State()

def load(s: State): Unit =
  Tauri.invoke[js.Array[js.Dynamic]]("player_list").foreach { arr =>
    val v = arr.toList.map(p =>
      PlayerV(
        p.channel.asInstanceOf[Int],
        p.label.asInstanceOf[String],
        p.exclusive.asInstanceOf[Boolean],
        p.items.asInstanceOf[js.Array[js.Dynamic]].toList.map(i =>
          Item(i.name.asInstanceOf[String], i.duration.asInstanceOf[Double], i.looped.asInstanceOf[Boolean], i.ok.asInstanceOf[Boolean])
        ),
        p.playing.asInstanceOf[js.Array[Int]].toList
      )
    )
    if (v != s.players.v) s.players := v
  }

def mounted(s: State): Unit = {
  load(s)
  s.subs.every(400, "players")(load(s))
}

def unmounted(s: State): Unit = s.subs.close()

def fadeMs(s: State): Double = if (s.fade.v) 800.0 else 0.0

def play(s: State, p: PlayerV, i: Int): Unit =
  if (i < p.items.size)
    Tauri.invoke[js.Any]("player_play", js.Dynamic.literal(channel = p.channel, index = i, fadeMs = if (p.exclusive) fadeMs(s) else 0.0))
      .failed.foreach(Store.error)

def stop(s: State, p: PlayerV, i: Option[Int]): Unit =
  Tauri.invoke[js.Any]("player_stop", js.Dynamic.literal(channel = p.channel, index = i.map(x => x: js.Any).getOrElse(null), fadeMs = fadeMs(s)))
    .failed.foreach(Store.error)

def toggle(s: State, p: PlayerV, i: Int): Unit = if (p.playing.contains(i)) stop(s, p, Some(i)) else play(s, p, i)

def addFiles(s: State, p: PlayerV): Unit =
  Tauri.invoke[js.Any]("player_add_files", js.Dynamic.literal(channel = p.channel)).onComplete { r =>
    r.failed.foreach(Store.error)
    load(s)
  }

def removeItem(s: State, p: PlayerV, i: Int): Unit =
  Tauri.invoke[js.Any]("player_remove_item", js.Dynamic.literal(channel = p.channel, index = i)).onComplete { r => r.failed.foreach(Store.error); load(s) }

def setLoop(s: State, p: PlayerV, i: Int, e: dom.Event): Unit =
  Tauri.invoke[js.Any]("player_set_loop", js.Dynamic.literal(channel = p.channel, index = i, looped = Ev.checked(e)))
    .onComplete { r => r.failed.foreach(Store.error); load(s) }

def create(s: State): Unit = {
  val label = if (s.label.v.trim.isEmpty) (if (s.bgm.v) "BGM" else "SE") else s.label.v.trim
  Tauri.invoke[Int]("player_create", js.Dynamic.literal(label = label, exclusive = s.bgm.v)).onComplete { r =>
    r.failed.foreach(Store.error)
    s.label := ""
    load(s)
  }
}

def removePlayer(s: State, p: PlayerV): Unit =
  Tauri.invoke[js.Any]("channel_remove", js.Dynamic.literal(id = p.channel)).onComplete { r => r.failed.foreach(Store.error); load(s) }


/** SE のキー(ショートカットの設定で変えられる) */
def key(p: PlayerV, i: Int): String =
  if (!p.exclusive && i < 9) Shortcuts.binding(s"se${i + 1}") match { case "" => ""; case k => Shortcuts.display(k) } else ""
</script>

<template>
  <div class="panel">
    <h3>SE・BGM</h3>
    <div class="col">
      <div v-for="p in s.players" class="player">
        <div class="row">
          <b class="grow">{{ p.label }}</b>
          <span class="muted small">{{ if (p.exclusive) "1 曲ずつ" else "重ねて鳴らす" }}</span>
          <button class="icon" title="ファイルを追加" @click="addFiles(s, p)">＋</button>
          <button class="icon" title="すべて止める" @click="stop(s, p, None)">■</button>
          <button class="icon" title="プレイヤーを削除" @click='Dialogs.confirm("プレイヤーの削除", "このプレイヤー(チャネル)と、登録した曲の一覧を削除します.", "削除")(removePlayer(s, p))'>×</button>
        </div>
        <div v-for="(it, i) in p.items" class="row item" :class='if (p.playing.contains(i)) "playing" else ""'>
          <span class="key mono">{{ key(p, i) }}</span>
          <button class="grow ellipsis left" :disabled="!it.ok" @click="toggle(s, p, i)">{{ if (p.playing.contains(i)) "■ " else "▶ " }}{{ it.name }}</button>
          <span class="muted small mono">{{ Fmt.clock(it.duration) }}</span>
          <label class="small" title="ループ"><input type="checkbox" :checked="it.looped" @change="setLoop(s, p, i, event)">⟳</label>
          <button class="icon" title="外す" @click="removeItem(s, p, i)">×</button>
        </div>
        <div v-if="p.items.isEmpty" class="muted small">「＋」で音声ファイル(WAV・FLAC・MP3・Ogg)を追加</div>
      </div>
      <label class="small"><input type="checkbox" v-model="s.fade"> フェードイン・アウト</label>
      <div class="row">
        <input type="text" class="grow" placeholder="新しいプレイヤーの名前" v-model="s.label" @keydown.enter="create(s)">
        <label class="small"><input type="checkbox" v-model="s.bgm"> BGM</label>
        <button @click="create(s)">作る</button>
      </div>
    </div>
  </div>
</template>
