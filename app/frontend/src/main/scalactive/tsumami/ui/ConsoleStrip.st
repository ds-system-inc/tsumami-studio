<script lang="scala">
import tsumami.store.*

// 縦型のストリップ: 名前、入力のノブと送信停止(自分のチャネル)、FX、モニターと配信のパン(ノブ)、SOLO とミュート、
// 下にモニターと配信のフェーダーと縦のメーター. ノブ・フェーダーの動きは Controls
case class Props(row: StripRow)

case class State(fxOpen: RV[Boolean] = RV(false), duckOpen: RV[Boolean] = RV(false), remoteOpen: RV[Boolean] = RV(false))

def initState() = State()

def fxCount(row: StripRow): String = {
  val n = StripOps.fxList(row).size
  if (n == 0) "FX" else s"FX $n"
}
</script>

<template>
  <div class="cstrip">
    <div class="cstrip-head">
      <b class="label-text" :title="props.row.label">{{ props.row.label }}</b>
      <button v-if="props.row.isLocal" class="icon" title="削除" @click="StripOps.remove(props.row)">×</button>
    </div>
    <div class="cstrip-knobs">
      <div v-if="props.row.isLocal" class="knob" title="入力(ドラッグ・ホイール. ダブルクリックで 0)" :data-key="props.row.key" data-param="gain_db" data-min="-30" data-max="24" data-step="0.5" data-default="0" :data-value='StripOps.get(props.row, "gain_db")'>
        <div class="knob-dial"></div><span class="knob-label">入力</span><span class="ctl-val"></span>
      </div>
      <label v-if="props.row.isLocal" class="tog" title="送信停止"><input type="checkbox" :checked='StripOps.on(props.row, "mute")' @change="StripOps.update(props.row)(_.mute = Ev.checked(event))">送信停止</label>
      <button v-if="props.row.isLocal" class="small fx-btn" title="エフェクト" @click="s.fxOpen := true">{{ Store.fxTick.mapC(_ => fxCount(props.row)) }}</button>
      <button v-if="props.row.isLocal && props.row.voice" class="small fx-btn tb-btn" :class='Mix.talkback.mapC(t => if (t.contains(props.row.key)) "on" else "")' title="トークバック: 押している間(長押し)、または短く押して切り替え. 配信・収録には入らない" @mousedown="Mix.tbDown(props.row)">TB</button>
      <span v-if="props.row.tbChannel" class="tb-badge" :class='Mix.talkback.mapC(t => if (t.contains(props.row.key)) "on" else "")' title="相手のトークバック. モニターにだけ流れる">TB</span>
      <button class="small fx-btn" :class='Store.fxTick.mapC(_ => if (Mix.duckOn(props.row)) "on" else "")' title="ダッキング(声で下げる)" @click="s.duckOpen := true">DUCK <span class="mono">{{ Mix.ducking.mapC(_ => Mix.duckLabel(props.row)) }}</span></button>
      <button v-if="!props.row.isLocal && props.row.voice && !props.row.tbChannel" class="small fx-btn" title="プロデューサーの操作" @click="s.remoteOpen := true">遠隔</button>
      <span v-if="!props.row.isLocal" class="muted small cstrip-delay">{{ StripOps.delay(props.row) }}</span>
      <div class="knob" title="モニターのパン(ダブルクリックで中央)" :data-key="props.row.key" data-param="monitor_pan" data-min="-1" data-max="1" data-step="0.05" data-default="0" :data-value='StripOps.get(props.row, "monitor_pan")'>
        <div class="knob-dial"></div><span class="knob-label">MON パン</span><span class="ctl-val"></span>
      </div>
      <div class="knob" title="配信のパン(ダブルクリックで中央)" :data-key="props.row.key" data-param="program_pan" data-min="-1" data-max="1" data-step="0.05" data-default="0" :data-value='StripOps.get(props.row, "program_pan")'>
        <div class="knob-dial"></div><span class="knob-label">配信 パン</span><span class="ctl-val"></span>
      </div>
    </div>
    <div class="cstrip-mutes">
      <label class="tog solo" title="SOLO: このチャネルだけをモニターに流す(配信の音は変わらない)"><input type="checkbox" :checked='StripOps.on(props.row, "solo")' @change="StripOps.update(props.row)(_.solo = Ev.checked(event))">S</label>
      <label class="tog" title="モニターのミュート"><input type="checkbox" :checked='StripOps.on(props.row, "monitor_mute")' @change="StripOps.update(props.row)(_.monitor_mute = Ev.checked(event))">M</label>
      <label class="tog" title="配信のミュート"><input type="checkbox" :checked='StripOps.on(props.row, "program_mute")' @change="StripOps.update(props.row)(_.program_mute = Ev.checked(event))">P</label>
    </div>
    <div class="cstrip-faders">
      <div class="fader" title="モニター(ドラッグ・ホイール. ダブルクリックで 0dB)" :data-key="props.row.key" data-param="monitor_db" data-min="-60" data-max="12" data-step="0.5" data-default="0" :data-value='StripOps.get(props.row, "monitor_db")'>
        <div class="fader-track"><div class="fader-zero"></div><div class="fader-thumb"></div></div><span class="ctl-val"></span><span class="knob-label">MON</span>
      </div>
      <canvas class="vmeter" :data-meter="props.row.key"></canvas>
      <div class="fader" title="配信(ドラッグ・ホイール. ダブルクリックで 0dB)" :data-key="props.row.key" data-param="program_db" data-min="-60" data-max="12" data-step="0.5" data-default="0" :data-value='StripOps.get(props.row, "program_db")'>
        <div class="fader-track"><div class="fader-zero"></div><div class="fader-thumb"></div></div><span class="ctl-val"></span><span class="knob-label">配信</span>
      </div>
    </div>
    <div v-if="s.fxOpen" class="modal-bg" @click="s.fxOpen := false">
      <div class="modal panel col" @click="event.stopPropagation()">
        <div class="row">
          <b class="grow">{{ props.row.label }} のエフェクト</b>
          <button class="icon" title="閉じる" @click="s.fxOpen := false">×</button>
        </div>
        <FxEditor :row="props.row" />
      </div>
    </div>
    <div v-if="s.duckOpen" class="modal-bg" @click="s.duckOpen := false">
      <div class="modal panel col" @click="event.stopPropagation()">
        <div class="row">
          <b class="grow">{{ props.row.label }} のダッキング</b>
          <button class="icon" title="閉じる" @click="s.duckOpen := false">×</button>
        </div>
        <DuckEditor :row="props.row" />
      </div>
    </div>
    <div v-if="s.remoteOpen" class="modal-bg" @click="s.remoteOpen := false">
      <div class="modal panel col" @click="event.stopPropagation()">
        <div class="row">
          <b class="grow">{{ props.row.label }} のプロデューサーの操作</b>
          <button class="icon" title="閉じる" @click="s.remoteOpen := false">×</button>
        </div>
        <RemoteCtl :row="props.row" />
      </div>
    </div>
  </div>
</template>
