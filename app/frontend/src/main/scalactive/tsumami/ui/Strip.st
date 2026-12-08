<script lang="scala">
import tsumami.store.*

// 横型のストリップ(名前・メーター・入力・エフェクト・モニターと配信の音量とパン・ダッキング・トークバック・プロデューサーの操作)
case class Props(row: StripRow)

case class State(duckOpen: RV[Boolean] = RV(false), remoteOpen: RV[Boolean] = RV(false))

def initState() = State()
</script>

<template>
  <div class="strip">
    <div class="row">
      <b class="grow label-text">{{ props.row.label }}</b>
      <span class="muted small">{{ StripOps.delay(props.row) }}</span>
      <span v-if="props.row.tbChannel" class="tb-badge" :class='Mix.talkback.mapC(t => if (t.contains(props.row.key)) "on" else "")' title="相手のトークバック(打ち合わせの声). モニターにだけ流れ、配信・収録には入らない">TB</span>
      <button v-if="props.row.isLocal && props.row.voice" class="small tb-btn" :class='Mix.talkback.mapC(t => if (t.contains(props.row.key)) "on" else "")' title="トークバック: 押している間(長押し)、または短く押して切り替え. 声は相手のモニターにだけ届き、配信・収録には入らない" @mousedown="Mix.tbDown(props.row)">TB</button>
      <label class="tog solo" title="SOLO: このチャネルだけをモニターに流す(配信の音は変わらない)"><input type="checkbox" :checked='StripOps.on(props.row, "solo")' @change="StripOps.update(props.row)(_.solo = Ev.checked(event))">S</label>
      <button v-if="props.row.isLocal" class="icon" title="削除" @click="StripOps.remove(props.row)">×</button>
    </div>
    <canvas class="meter" :data-meter="props.row.key"></canvas>
    <div v-if="props.row.isLocal" class="ctl">
      <span>入力</span>
      <input type="range" min="-30" max="24" step="0.5" :value='StripOps.get(props.row, "gain_db")' @input="StripOps.update(props.row)(_.gain_db = Ev.num(event))">
      <label class="small"><input type="checkbox" :checked='StripOps.on(props.row, "mute")' @change="StripOps.update(props.row)(_.mute = Ev.checked(event))"> 送信停止</label>
    </div>
    <FxEditor v-if="props.row.isLocal" :row="props.row" />
    <div class="ctl">
      <span>モニター</span>
      <input type="range" min="-60" max="12" step="0.5" :value='StripOps.get(props.row, "monitor_db")' @input="StripOps.update(props.row)(_.monitor_db = Ev.num(event))">
      <input type="range" class="pan" min="-1" max="1" step="0.05" :value='StripOps.get(props.row, "monitor_pan")' @input="StripOps.update(props.row)(_.monitor_pan = Ev.num(event))" title="パン">
      <label class="small"><input type="checkbox" :checked='StripOps.on(props.row, "monitor_mute")' @change="StripOps.update(props.row)(_.monitor_mute = Ev.checked(event))"> ミュート</label>
    </div>
    <div v-if="props.row.tbChannel" class="muted small">トークバックは配信に乗りません</div>
    <div v-if="!props.row.tbChannel" class="ctl">
      <span>配信</span>
      <input type="range" min="-60" max="12" step="0.5" :value='StripOps.get(props.row, "program_db")' @input="StripOps.update(props.row)(_.program_db = Ev.num(event))">
      <input type="range" class="pan" min="-1" max="1" step="0.05" :value='StripOps.get(props.row, "program_pan")' @input="StripOps.update(props.row)(_.program_pan = Ev.num(event))" title="パン">
      <label class="small"><input type="checkbox" :checked='StripOps.on(props.row, "program_mute")' @change="StripOps.update(props.row)(_.program_mute = Ev.checked(event))"> ミュート</label>
    </div>
    <div class="row strip-more">
      <button class="small" :class='Store.fxTick.mapC(_ => if (Mix.duckOn(props.row)) "on" else "")' title="ダッキング(声で下げる)" @click="s.duckOpen := !s.duckOpen.v">ダッキング <span class="mono">{{ Mix.ducking.mapC(_ => Mix.duckLabel(props.row)) }}</span></button>
      <button v-if="!props.row.isLocal && props.row.voice && !props.row.tbChannel" class="small" title="プロデューサーの操作: 相手のマイクの入力の音量・送信停止を変える" @click="s.remoteOpen := !s.remoteOpen.v">遠隔操作</button>
    </div>
    <DuckEditor v-if="s.duckOpen" :row="props.row" />
    <RemoteCtl v-if="s.remoteOpen" :row="props.row" />
  </div>
</template>
