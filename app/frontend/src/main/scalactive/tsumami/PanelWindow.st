<script lang="scala">
import org.scalajs.dom
import tsumami.store.*
import tsumami.ui.*

// 別ウィンドウ(`?win=<ID>`. 映像はない). 中のパネルを上から順に並べる. 「＋」でほかのパネルをこのウィンドウに入れる
def mounted(): Unit = Store.init()

def add(e: dom.Event): Unit = {
  val id = Ev.value(e)
  Layout.windowId.filter(_ => id.nonEmpty).foreach(w => Layout.requestMove(id, w))
  e.target.asInstanceOf[dom.HTMLSelectElement].value = ""
}
</script>

<template>
  <div class="panel-window">
    <div class="row win-bar">
      <select class="grow small" title="ほかのパネルをこのウィンドウに入れる(列・ほかのウィンドウから動かす)" @change="add(event)">
        <option value="">＋ パネルをこのウィンドウに入れる…</option>
        <option v-for="p in Layout.windowPanels.mapC(ps => Layout.panels.filterNot(d => ps.contains(d.id)))" :value="p.id">{{ p.title }}</option>
      </select>
    </div>
    <PanelBox v-for="id in Layout.windowPanels" :pid="id" :detached="true" />
    <div class="toasts">
      <div class="toast" v-for="t in Store.toasts">{{ t }}</div>
    </div>
  </div>
</template>
