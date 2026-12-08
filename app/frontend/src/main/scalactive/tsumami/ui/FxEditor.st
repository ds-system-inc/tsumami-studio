<script lang="scala">
import tsumami.store.*

// 自分のチャネルのエフェクト(エコーキャンセル・エフェクトの追加と調整). 横型のストリップと、縦型の「FX」から使う
case class Props(row: StripRow)
</script>

<template>
    <div class="fx">
      <label v-if="props.row.mic" class="small" title="スピーカーで聞くとき、マイクに回り込んだ相手の声を消す"><input type="checkbox" :checked='StripOps.on(props.row, "aec")' @change="StripOps.update(props.row)(_.aec = Ev.checked(event))"> エコーキャンセル</label>
      <div v-for="(e, i) in Store.fxTick.mapC(_ => StripOps.fxList(props.row))" class="fx-item">
        <div class="row small"><b class="grow">{{ StripOps.kindOf(e)._2 }}</b><button class="icon" @click="StripOps.removeFx(props.row, i)">×</button></div>
        <div v-for="p in StripOps.kindOf(e)._3" class="ctl fx-ctl">
          <span>{{ p._2 }}</span>
          <input type="range" :min="p._3.toString" :max="p._4.toString" :step="p._5.toString" :value="e.selectDynamic(p._1).toString" @input="StripOps.setParam(props.row, e, p._1, event)">
          <span class="muted mono">{{ e.selectDynamic(p._1).toString.take(5) }}</span>
        </div>
      </div>
      <select class="small" @change="StripOps.addFx(props.row, event)">
        <option value="">＋ エフェクトを追加</option>
        <option v-for="k in StripOps.kinds" :value="k._1">{{ k._2 }}</option>
      </select>
    </div>
</template>
