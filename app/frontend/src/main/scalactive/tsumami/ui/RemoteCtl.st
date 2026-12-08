<script lang="scala">
import tsumami.store.*

// プロデューサーの操作: 相手のマイクの入力の音量・送信停止を遠隔で変える(相手が許可しているときだけ効く)
case class Props(row: StripRow)
</script>

<template>
  <div class="fx">
    <div class="ctl fx-ctl">
      <span>相手の入力</span>
      <input type="range" min="-30" max="24" step="0.5" :value="Mix.producers.mapC(_ => Mix.producerGain(props.row))" @change="Mix.producerSet(props.row, Some(Ev.num(event)), None)">
      <label class="small"><input type="checkbox" :checked="Mix.producers.mapC(_ => Mix.producerMute(props.row))" @change="Mix.producerSet(props.row, None, Some(Ev.checked(event)))"> 送信停止</label>
    </div>
    <div class="muted small">{{ Mix.producers.mapC(_ => Mix.producerNote(props.row)) }}</div>
  </div>
</template>
