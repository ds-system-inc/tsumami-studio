<script lang="scala">
import org.scalajs.dom
import tsumami.store.*

// パネルの一覧: 見せる・隠す、別ウィンドウに出す・戻す、既定の配置に戻す
def label(st: String): String = st match {
  case "detached" => "別ウィンドウ"
  case "hidden"   => "隠している"
  case _          => "表示中"
}

/** 別ウィンドウに入れる: new なら新しいウィンドウ、ほかはそのウィンドウの下に */
def toWindow(id: String, e: dom.Event): Unit = {
  Ev.value(e) match {
    case ""    => ()
    case "new" => Layout.detach(id)
    case w     => Layout.moveTo(id, w)
  }
  e.target.asInstanceOf[dom.HTMLSelectElement].value = ""
}

def where(id: String, st: String): String =
  if (st == "detached") Layout.windowOf(id).flatMap(w => Layout.windowList.v.find(_._1 == w)).map(w => s"別ウィンドウ ${w._1.drop(1)}").getOrElse(label(st))
  else label(st)
</script>

<template>
  <div v-if="Layout.menuOpen" class="modal-bg" @click="Layout.menuOpen := false">
    <div class="modal panel col" @click="event.stopPropagation()">
      <div class="row">
        <b class="grow">パネル</b>
        <button class="icon" title="閉じる" @click="Layout.menuOpen := false">×</button>
      </div>
      <div class="muted small">パネルの見出しの ⠿ をドラッグすると並べ替えられます(左右の列の間も動かせます). ⧉ で別のウィンドウに出します. 1 つの別ウィンドウに複数のパネルを入れられます(下の「ウィンドウへ」か、別ウィンドウの上の「＋」). 別ウィンドウを閉じると、中のパネルは元の列に戻ります</div>
      <div class="panel-list">
        <div v-for="p in Layout.panels" class="row">
          <span class="grow">{{ p.title }}</span>
          <span class="muted small">{{ Layout.status.mapC(m => where(p.id, m.getOrElse(p.id, ""))) }}</span>
          <button v-if='Layout.status.mapC(_.get(p.id).contains("hidden"))' class="small" @click="Layout.show(p.id)">見せる</button>
          <button v-if='Layout.status.mapC(_.get(p.id).contains("shown"))' class="small" @click="Layout.hide(p.id)">隠す</button>
          <select class="small" title="別ウィンドウに出す・ほかの別ウィンドウに入れる" @change="toWindow(p.id, event)">
            <option value="">ウィンドウへ…</option>
            <option value="new">新しいウィンドウ</option>
            <option v-for="w in Layout.windowList" :value="w._1">別ウィンドウ {{ w._1.drop(1) }}({{ w._2 }})</option>
          </select>
          <button v-if='Layout.status.mapC(_.get(p.id).contains("detached"))' class="small" @click="Layout.dock(p.id)">列に戻す</button>
        </div>
      </div>
      <div class="row">
        <button @click="Layout.reset()">既定の配置に戻す</button>
        <span class="grow"></span>
        <button class="primary" @click="Layout.menuOpen := false">閉じる</button>
      </div>
    </div>
  </div>
</template>
