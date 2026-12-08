<script lang="scala">
import scala.scalajs.js
import org.scalajs.dom
import tsumami.tauri.Tauri
import Tauri.given
import tsumami.store.*

case class State(
    now: RV[Double] = RV(js.Date.now()),
    subs: Subs = Subs(),
    open: RV[String] = RV(""),
    /** 今の収録の開始(共通時刻)とマーカー */
    startedUs: RV[Double] = RV(0),
    marks: RV[List[MarkerRow]] = RV(Nil)
)

def initState() = State()

def mounted(s: State): Unit = {
  // 収録の経過時間は、収録中でパネルが見えている間だけ進める
  s.subs.every(500, "recording")(if (Store.recordingSince.v.nonEmpty) s.now := js.Date.now())
  s.subs.listen[js.Dynamic]("recording")(v => applyStatus(s, v))
  Tauri.invoke[js.Dynamic]("record_status").foreach(v => applyStatus(s, v))
}

def applyStatus(s: State, v: js.Dynamic): Unit = {
  s.startedUs := Fmt.num(v.started_us).getOrElse(0.0)
  s.marks := Fmt.arr(v.markers).map(MarkerRow.of)
}

def mark(): Unit = Shortcuts.run("mark")

/** マーカーの名前を変える. dir は保存した収録のフォルダ(空なら今の収録) */
def rename(dir: String, id: String, e: dom.Event): Unit = {
  val name = Ev.value(e)
  val args = js.Dynamic.literal(id = id, name = name)
  if (dir.nonEmpty) args.dir = dir
  Tauri.invoke[js.Any]("record_mark_rename", args).failed.foreach(Store.error)
}

/** 収録の開始からの時刻 */
def at(startedUs: Double, m: MarkerRow): String = Fmt.clock((m.timeUs - startedUs) / 1e6)

def markKey: String = Shortcuts.label("mark")
def unmounted(s: State): Unit = s.subs.close()

/** 開始・書き出しの二度押しを捨てる */
private var starting = false
private var exporting = Set.empty[String]

def start(all: Boolean): Unit = if (!starting) {
  starting = true
  Tauri.invoke[js.Any]("record_start", js.Dynamic.literal(all = all)).onComplete { r =>
    starting = false
    r.failed.foreach(Store.error)
  }
}

def stop(): Unit =
  Tauri.invoke[js.Any]("record_stop").onComplete {
    case scala.util.Success(_) => Store.loadRecordings()
    case scala.util.Failure(e) => Store.error(e)
  }

def elapsed(s: State): String = Store.recordingSince.v match {
  case Some(t) => Fmt.clock((s.now.v - t) / 1000)
  case None    => ""
}

def send(path: String): Unit =
  Tauri.invoke[js.Any]("file_send", js.Dynamic.literal(path = path)).onComplete {
    case scala.util.Success(_) => Store.toast("送り始めました")
    case scala.util.Failure(e) => Store.error(e)
  }

def sendAll(r: RecSession): Unit = r.files.foreach(f => send(f.path))

def exportAligned(r: RecSession): Unit = if (!exporting(r.dir)) {
  exporting += r.dir
  Store.toast("位置をそろえて書き出しています")
  Tauri.invoke[String]("record_export", js.Dynamic.literal(dir = r.dir)).andThen(_ => exporting -= r.dir).onComplete {
    case scala.util.Success(d) =>
      Store.toast("書き出しました(aligned フォルダ)")
      Store.loadRecordings()
      Store.openFolder(d)
    case scala.util.Failure(e) => Store.error(e)
  }
}

def toggle(s: State, name: String): Unit = s.open := (if (s.open.v == name) "" else name)

def pct(t: TransferRow): String = t.state match {
  case "waiting" => if (t.size <= 0) "待機中" else f"待機中 ${t.done / t.size * 100}%.0f%%"
  case "failed"  => "失敗"
  case "rejected" => "相手が断りました"
  case _         => if (t.size <= 0) "" else f"${t.done / t.size * 100}%.0f%%"
}

def arrow(t: TransferRow): String = if (t.direction == "send") s"→ ${t.peer}" else s"← ${t.peer}"
</script>

<template>
  <div class="panel">
    <h3>収録</h3>
    <div class="col">
      <template v-if="Store.recordingSince.mapC(_.nonEmpty)">
        <div class="row">
          <span class="rec-dot"></span>
          <b class="grow mono">収録中 {{ s.now.mapC(_ => elapsed(s)) }}</b>
          <button title="全員の収録に同じ印を入れます" @click="mark()">◆ 印<span class="hint muted small"> {{ markKey }}</span></button>
          <button class="danger" @click='Dialogs.confirm("収録の停止", "収録を止めます. 全員の収録なら、ほかの人の収録も止まります.", "停止")(stop())'>停止</button>
        </div>
        <div v-for="m in s.marks" class="row small marker-row">
          <span class="mono muted time">{{ at(s.startedUs.v, m) }}</span>
          <input type="text" class="grow" :value="m.name" @change='rename("", m.id, event)'>
          <span class="muted">{{ m.by }}</span>
        </div>
      </template>
      <template v-else>
        <div class="row">
          <button class="primary grow" @click="start(true)">● 全員で収録</button>
          <button @click="start(false)">自分だけ</button>
        </div>
        <span class="muted small">各自の端末で、自分のチャネルをそれぞれ別のファイルに録ります</span>
      </template>
      <div class="row">
        <b class="grow small">保存した収録</b>
        <button class="icon" title="一覧を読み直す" @click="Store.loadRecordings()">↻</button>
        <button class="icon" title="フォルダを開く" @click='Store.openFolder()'>📂</button>
      </div>
      <div class="rec-list">
        <div v-for="r in Store.recordings" class="rec-item">
          <div class="row">
            <button class="grow mono small link" @click="toggle(s, r.name)">{{ r.name }}</button>
            <span v-if="r.markers.nonEmpty" class="muted small">◆ {{ r.markers.size }}</span>
            <span class="muted small">{{ r.files.size }} 件</span>
          </div>
          <div v-if="s.open.mapC(_ == r.name)" class="col rec-files">
            <div v-for="f in r.files" class="row small">
              <span class="grow mono ellipsis">{{ f.name }}</span>
              <span class="muted">{{ Fmt.bytes(f.size) }}</span>
              <button class="icon" title="全員に送る" @click="send(f.path)">↗</button>
            </div>
            <div v-if="r.markers.nonEmpty" class="small muted">マーカー(書き出すと markers.txt と MKV のチャプターに入ります)</div>
            <div v-for="m in r.markers" class="row small marker-row">
              <span class="mono muted time">{{ at(r.startedUs, m) }}</span>
              <input type="text" class="grow" :value="m.name" @change="rename(r.dir, m.id, event)">
              <span class="muted">{{ m.by }}</span>
            </div>
            <div class="row">
              <button @click="sendAll(r)">全部を全員に送る</button>
              <button title="全員の分の先頭と長さをそろえた WAV・MKV を書き出す" @click="exportAligned(r)">そろえて書き出す</button>
              <button @click="Store.openFolder(r.dir)">フォルダを開く</button>
            </div>
          </div>
        </div>
      </div>
      <Collect />
      <div v-if="Store.transfers.mapC(_.nonEmpty)" class="col">
        <b class="small">送受信</b>
        <span class="muted small">途中で切れた送信は、次にその相手とつながったときに続きから送ります</span>
        <div v-for="t in Store.transfers" class="row small">
          <span class="grow mono ellipsis">{{ t.name }}</span>
          <span class="muted">{{ arrow(t) }} {{ pct(t) }}</span>
        </div>
      </div>
    </div>
  </div>
</template>
