<script lang="scala">
import scala.scalajs.js
import org.scalajs.dom
import tsumami.tauri.Tauri
import Tauri.given
import tsumami.store.*

// 収録の回収の進み具合(収録のパネルの中). 集める側は参加者ごと、送る側は自分の分の送り具合
case class PeerRow(uid: String, nickname: String, phase: String, total: Double, done: Double, bps: Double, eta: Option[Double])
case class CollectRow(session: String, name: String, dir: String, role: String, exported: String, exporting: Boolean, peers: List[PeerRow])

case class State(
    auto: RV[Boolean] = RV(true),
    items: RV[List[CollectRow]] = RV(Nil),
    /** 自動で書き出したフォルダ(「フォルダを開く」を出す) */
    exported: RV[String] = RV(""),
    subs: Subs = Subs()
)

def initState() = State()

def mounted(s: State): Unit = {
  load(s)
  // 収録のパネルが見えている間だけ読む
  s.subs.every(1000, "recording")(load(s))
  s.subs.listen[js.Dynamic]("collect_exported") { v =>
    s.exported := str(v.dir)
    Store.toast("全員の分をそろえて書き出しました")
    load(s)
  }
}

def unmounted(s: State): Unit = s.subs.close()

def str(v: js.Dynamic): String = Fmt.str(v)
def n(v: js.Dynamic): Double = Fmt.num(v).getOrElse(0.0)

def load(s: State): Unit =
  Tauri.invoke[js.Dynamic]("record_collect").foreach { v =>
    if (Fmt.bool(v.auto_export) != s.auto.v) s.auto := Fmt.bool(v.auto_export)
    val items = Fmt.arr(v.items).take(5).map(c =>
      CollectRow(
        str(c.session), str(c.name), str(c.dir), str(c.role), str(c.exported), Fmt.bool(c.exporting),
        Fmt.arr(c.peers).map(p =>
          PeerRow(
            str(p.uid), str(p.nickname), str(p.phase), n(p.total), n(p.done), n(p.bps),
            Fmt.num(p.eta_s)
          )
        )
      )
    )
    if (items != s.items.v) s.items := items
  }

def setAuto(s: State, e: dom.Event): Unit = {
  val on = Ev.checked(e)
  s.auto := on
  Tauri.invoke[js.Any]("record_collect_auto", js.Dynamic.literal(on = on)).failed.foreach(Store.error)
}

def skip(s: State, c: CollectRow, p: PeerRow): Unit =
  Tauri.invoke[js.Any]("record_collect_skip", js.Dynamic.literal(session = c.session, uid = p.uid)).onComplete { r =>
    r.failed.foreach(Store.error)
    load(s)
  }

def pct(p: PeerRow): Double = if (p.total <= 0) 0 else p.done / p.total * 100

def phaseText(c: CollectRow, p: PeerRow): String = p.phase match {
  case "pending" => if (c.role == "host") "送り待ち" else "送り始めを待っています"
  case "sending" =>
    val rest = p.eta.map(e => s"・残り約 ${Fmt.duration(e)}").getOrElse("")
    val speed = if (p.bps > 0) s"・${Fmt.bytes(p.bps)}/秒" else ""
    if (c.role == "host") f"送信中 ${pct(p)}%.0f%%$speed$rest" else f"あと ${100 - pct(p)}%.0f%%$speed$rest"
  case "done"   => if (c.role == "host") "届いた" else "送り終えた"
  case "failed" => "確認失敗(内容が一致しません)"
  case "away"   => "相手が退出中(次につながったら続き)"
  case "rejected" => "相手に断られました(ディスクの空きが足りないなど. 次につながったら送り直し)"
  case other    => other
}

def phaseClass(p: PeerRow): String = p.phase match {
  case "done"   => "small st-done"
  case "failed" | "rejected" => "small st-failed"
  case _        => "small muted"
}

def who(c: CollectRow, p: PeerRow): String =
  if (c.role == "host") s"${p.nickname}(${Fmt.bytes(p.total)})" else s"自分の分 → ${p.nickname}(${Fmt.bytes(p.total)})"

def summary(c: CollectRow): String =
  if (c.role != "host") "送る側"
  else if (c.exporting) "書き出し中…"
  else if (c.exported.nonEmpty) "書き出し済み"
  else s"${c.peers.count(_.phase == "done")} / ${c.peers.size} 人"

def showBar(p: PeerRow): Boolean = p.phase == "sending" || (p.phase == "away" && p.done > 0)
</script>

<template>
  <div>
  <div v-if="s.items.mapC(_.nonEmpty)" class="collect">
    <div class="row">
      <b class="grow small">回収(全員の収録を始めた人に集める)</b>
      <label class="small" title="全員の分が届いたら、位置をそろえた書き出しを自動で始めます"><input type="checkbox" :checked="s.auto" @change="setAuto(s, event)"> そろったら自動で書き出す</label>
    </div>
    <div v-if="s.exported.mapC(_.nonEmpty)" class="row small">
      <span class="grow">全員の分をそろえて書き出しました</span>
      <button class="small" @click="Store.openFolder(s.exported.v)">フォルダを開く</button>
      <button class="icon" title="閉じる" @click='s.exported := ""'>×</button>
    </div>
    <div v-for="c in s.items" class="collect-item">
      <div class="row small">
        <span class="grow mono ellipsis" :title="c.dir">{{ c.name }}</span>
        <span class="muted">{{ summary(c) }}</span>
        <button v-if="c.exported.nonEmpty" class="small" @click="Store.openFolder(c.exported)">フォルダを開く</button>
      </div>
      <div v-for="p in c.peers" class="col">
        <div class="row small">
          <span class="grow ellipsis">{{ who(c, p) }}</span>
          <span :class="phaseClass(p)">{{ phaseText(c, p) }}</span>
          <button v-if='c.role == "host" && p.phase != "done"' class="icon" title="この人の分を待たない(収録していなかった人など)" @click="skip(s, c, p)">×</button>
        </div>
        <progress v-if="showBar(p)" max="100" :value="pct(p).toString"></progress>
      </div>
    </div>
  </div>
  </div>
</template>
