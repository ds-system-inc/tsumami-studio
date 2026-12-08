<script lang="scala">
import tsumami.store.*

// ダッキング(このチャネルを、マイク・相手のマイクの声があるあいだ下げる. モニター・配信の両方に効く)
case class Props(row: StripRow)
</script>

<template>
  <div class="fx">
    <label class="small" title="BGM などに使う. 自分のマイク・相手のマイクの声がしきい値を超えているあいだ、このチャネルを下げる"><input type="checkbox" :checked="Store.fxTick.mapC(_ => Mix.duckOn(props.row))" @change='Mix.setDuck(props.row, "on", Ev.checked(event))'> ダッキング(声で下げる) <span class="muted mono">{{ Mix.ducking.mapC(_ => Mix.duckLabel(props.row)) }}</span></label>
    <div v-for="p in Mix.duckParams" class="ctl fx-ctl">
      <span>{{ p._2 }}</span>
      <input type="range" :min="p._3.toString" :max="p._4.toString" :step="p._5.toString" :value="Mix.duck(props.row).selectDynamic(p._1).toString" @input="Mix.setDuck(props.row, p._1, Ev.num(event))">
      <span class="muted mono">{{ Mix.duck(props.row).selectDynamic(p._1).toString.take(5) }}</span>
    </div>
  </div>
</template>
