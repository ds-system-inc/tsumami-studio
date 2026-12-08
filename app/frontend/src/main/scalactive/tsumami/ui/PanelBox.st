<script lang="scala">
import tsumami.store.*

// 1 つのパネルと、その操作(ドラッグで並べ替え・最小化・別ウィンドウに出す・隠す / 別ウィンドウでは列に戻す)
// 最小化は列のときだけ(見出しだけを出す). 見出しのクリックでも切り替える
case class Props(pid: String, detached: Boolean)

def collapsedClass(pid: String, detached: Boolean) =
  Layout.collapsed.mapC(c => if (!detached && c(pid)) "panel-box collapsed" else "panel-box")

/** 見出し(h3)のクリックで最小化を切り替える(列のときだけ) */
def titleClick(e: org.scalajs.dom.Event, pid: String, detached: Boolean): Unit = e.target match {
  case el: org.scalajs.dom.Element if !detached && el.tagName == "H3" && el.closest(".panel-box > .panel") != null => Layout.toggleCollapsed(pid)
  case _ => ()
}
</script>

<template>
  <div :class="collapsedClass(props.pid, props.detached)" :data-panel="props.pid" @click="titleClick(event, props.pid, props.detached)">
    <div class="panel-tools">
      <span v-if="!props.detached" class="drag-handle" title="ドラッグで並べ替える(左右の列の間も動かせる)" @mousedown="Layout.startDrag(event, props.pid)">⠿</span>
      <button v-if="!props.detached" class="icon" :title='Layout.collapsed.mapC(c => if (c(props.pid)) "元に戻す" else "最小化(見出しだけにする)")' @click="Layout.toggleCollapsed(props.pid)">{{ Layout.collapsed.mapC(c => if (c(props.pid)) "▸" else "▾") }}</button>
      <button v-if="!props.detached" class="icon" title="別のウィンドウに出す" @click="Layout.detach(props.pid)">⧉</button>
      <button v-if="!props.detached" class="icon" title="隠す(上のバーの「パネル」で戻せる)" @click="Layout.hide(props.pid)">×</button>
      <button v-if="props.detached" class="icon" title="元の列に戻す" @click="Layout.requestDock(props.pid)">⇲</button>
    </div>
    <Profile v-if='props.pid == "profile"' />
    <Connection v-if='props.pid == "connection"' />
    <Room v-if='props.pid == "room"' />
    <Chat v-if='props.pid == "chat"' />
    <Comments v-if='props.pid == "comments"' />
    <Recording v-if='props.pid == "recording"' />
    <Output v-if='props.pid == "output"' />
    <Players v-if='props.pid == "players"' />
    <Mixer v-if='props.pid == "mixer"' />
    <BroadcastHealth v-if='props.pid == "health"' />
  </div>
</template>
