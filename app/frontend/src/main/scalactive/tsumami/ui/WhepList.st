<script lang="scala">
import scala.scalajs.js
import tsumami.tauri.Tauri
import Tauri.given
import tsumami.store.*

// つないでいるサーバーの配信(WHEP)の状態と、止める(ミキサーのパネルに出す. 追加は「音声チャネルを追加」)
case class WhepRow(audio: Int, label: String, target: String, status: String, live: Boolean)

case class State(wheps: RV[List[WhepRow]] = RV(Nil), subs: Subs = Subs())

def initState() = State()

def mounted(s: State): Unit = {
  load(s)
  s.subs.every(2000, "mixer")(load(s))
}

def unmounted(s: State): Unit = s.subs.close()

def load(s: State): Unit =
  Tauri.invoke[js.Array[js.Dynamic]]("whep_list").foreach { a =>
    val v = a.toList.map(w => WhepRow(Fmt.num(w.audio).fold(0)(_.toInt), Fmt.str(w.label), Fmt.str(w.target), Fmt.str(w.status), Fmt.bool(w.live)))
    if (v != s.wheps.v) s.wheps := v
  }

def remove(s: State, w: WhepRow): Unit =
  Tauri.invoke[js.Any]("channel_remove", js.Dynamic.literal(id = w.audio)).onComplete { r => r.failed.foreach(Store.error); load(s) }
</script>

<template>
  <div v-if="s.wheps.mapC(_.nonEmpty)" class="col whep-list">
    <b class="small">サーバーの配信(WHEP)</b>
    <div v-for="w in s.wheps" class="row whep-row">
      <b>{{ w.label }}</b>
      <span class="grow ellipsis" :class='if (w.live) "muted" else "warn"' :title="w.target">{{ w.status }}</span>
      <button class="icon" title="止めてチャネルを消す" @click="remove(s, w)">×</button>
    </div>
  </div>
</template>
