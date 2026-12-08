<script lang="scala">
import scala.scalajs.js
import tsumami.tauri.Tauri
import Tauri.given
import tsumami.store.*

// 出力(モニターのデバイス・全体の音量・モニターと配信のバスのメーター)と、配信バスの仕上げ
// (最後のリミッター・ラウドネスメーター. 設定は audio_bus.json)
case class State(outputs: RV[List[String]] = RV(Nil), output: RV[String] = RV(""), masterDb: RV[String] = RV("0"))

def initState() = State()

def mounted(s: State): Unit = reload(s)

def reload(s: State): Unit =
  Tauri.invoke[js.Dynamic]("audio_devices").foreach { d =>
    s.outputs := d.outputs.asInstanceOf[js.Array[String]].toList
    // 一覧のあとに選んでいるものを入れる(一覧より先だと select が選べない)
    Tauri.invoke[js.Dynamic]("audio_output_state").foreach { o =>
      s.output := Fmt.str(o.device)
      s.masterDb := Fmt.num(o.master_db).getOrElse(0.0).toString
    }
  }

def setOutput(s: State): Unit =
  Tauri.invoke[String]("audio_set_output", js.Dynamic.literal(device = s.output.v)).onComplete {
    case scala.util.Success(name) => Store.toast(s"出力: $name")
    case scala.util.Failure(e)    => Store.error(e)
  }

val targets: List[(Double, String)] = List((-14.0, "-14(YouTube など)"), (-16.0, "-16(ポッドキャスト)"), (-18.0, "-18"), (-23.0, "-23(放送 EBU R128)"), (-24.0, "-24(放送 ATSC)"))

def setLimiter(e: org.scalajs.dom.Event): Unit = {
  val p = Mix.program.v
  Mix.setProgram(Ev.checked(e), p.ceilingDb, Mix.target.v)
}

def setCeiling(e: org.scalajs.dom.Event): Unit = {
  val p = Mix.program.v
  Mix.setProgram(p.limiter, Ev.num(e), Mix.target.v)
}

def setTarget(e: org.scalajs.dom.Event): Unit = {
  val p = Mix.program.v
  Mix.setProgram(p.limiter, p.ceilingDb, Ev.num(e))
}

def master(e: org.scalajs.dom.Event): Unit =
  Tauri.fire("audio_master", js.Dynamic.literal(db = Ev.num(e)))
</script>

<template>
  <div class="panel">
    <h3>出力(モニター) <span v-if="Store.soloActive" class="solo-badge" title="SOLO のチャネルだけを聞いています(配信の音は変わらない)">SOLO 中</span></h3>
    <div v-if="Mix.receivingTb.mapC(_.nonEmpty)" class="tb-recv" title="相手のトークバック(打ち合わせの声). モニターにだけ流れ、配信・収録には入らない">トークバック受信中: {{ Mix.receivingTb.mapC(_.mkString("、")) }}</div>
    <div class="col">
      <select v-model="s.output" @change="setOutput(s)">
        <option value="">既定のデバイス</option>
        <option v-for="d in s.outputs" :value="d">{{ d }}</option>
      </select>
      <div class="ctl">
        <span>全体</span>
        <input type="range" min="-60" max="12" step="0.5" :value="s.masterDb" @input="master(event)">
      </div>
      <canvas class="meter" data-meter="bus:monitor"></canvas>
      <div class="muted small">配信バス</div>
      <canvas class="meter" data-meter="bus:program"></canvas>
      <div class="ctl">
        <label class="small" title="配信バスの最後のリミッター(5ms 先読み). 上限を超える音を出さない"><input type="checkbox" :checked="Mix.program.mapC(_.limiter)" @change="setLimiter(event)"> リミッター</label>
        <input type="range" min="-6" max="0" step="0.1" :value="Mix.program.mapC(_.ceilingDb.toString)" @change="setCeiling(event)" title="上限(dBFS)">
        <span class="mono small">{{ Mix.program.mapC(p => f"${p.ceilingDb}%.1f dB") }}</span>
        <span class="mono small gr" title="リミッターが下げている量">{{ Mix.program.mapC(p => if (p.limiter && p.reductionDb < -0.05) f"GR ${p.reductionDb}%.1f" else "") }}</span>
      </div>
      <div class="loudness" title="ITU-R BS.1770 のラウドネス(LUFS). 目標から ±1 LU は緑、1 LU より大きいと赤、3 LU より小さいと青">
        <div><span class="muted small">M</span><b :class="Mix.program.mapC(p => Mix.lufsClass(p.momentary))">{{ Mix.program.mapC(p => Mix.lufs(p.momentary)) }}</b></div>
        <div><span class="muted small">S</span><b :class="Mix.program.mapC(p => Mix.lufsClass(p.shortTerm))">{{ Mix.program.mapC(p => Mix.lufs(p.shortTerm)) }}</b></div>
        <div title="積分(配信を始めてから. ↺ で数え直す)"><span class="muted small">I</span><b :class="Mix.program.mapC(p => Mix.lufsClass(p.integrated))">{{ Mix.program.mapC(p => Mix.lufs(p.integrated)) }}</b></div>
        <button class="icon" title="積分ラウドネスを数え直す" @click='Tauri.fire("audio_loudness_reset")'>↺</button>
      </div>
      <div class="row small">
        <span class="muted">目標</span>
        <select class="grow" @change="setTarget(event)">
          <option v-for="t in targets" :value="t._1.toString" :selected="Mix.target.mapC(_ == t._1)">{{ t._2 }} LUFS</option>
        </select>
      </div>
    </div>
  </div>
</template>
