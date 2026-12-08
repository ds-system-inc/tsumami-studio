<script lang="scala">
import tsumami.store.*
import tsumami.ui.*

def mounted(): Unit = Store.init()
</script>

<template>
  <div class="shell">
    <header class="topbar">
      <button class="icon panel-toggle" :class='Prefs.leftOpen.mapC(o => if (o) "on" else "")' title="左のパネルを開く・閉じる" @click="Prefs.toggle(true)">◧</button>
      <span class="brand">Tsumami Studio</span>
      <span class="muted">{{ Store.version }}</span>
      <span class="grow"></span>
      <span v-if="Store.recordingSince.mapC(_.nonEmpty)" class="rec-badge">● 収録中</span>
      <span v-if="Store.session.mapC(_.room.nonEmpty)">ルーム: {{ Store.session.mapC(_.room) }}</span>
      <span>{{ Store.nickname }}</span>
      <button class="small" title="パネルを見せる・隠す・別ウィンドウに出す" @click="Layout.menuOpen := true">パネル</button>
      <button class="small" title="キーボードショートカットの設定" @click="Prefs.settingsOpen := true">ショートカット</button>
      <button class="icon panel-toggle" :class='Prefs.rightOpen.mapC(o => if (o) "on" else "")' title="右のパネルを開く・閉じる" @click="Prefs.toggle(false)">◨</button>
    </header>
    <div class="body">
      <aside class="side side-left">
        <PanelBox v-for="id in Layout.leftShown" :pid="id" :detached="false" />
        <div v-if="Layout.leftShown.mapC(_.isEmpty)" class="muted small empty-side">パネルはありません(上のバーの「パネル」で見せる・ここへドラッグする)</div>
      </aside>
      <div class="resizer resizer-left" title="ドラッグで幅を変える(ダブルクリックで元に戻す)" @mousedown="Prefs.drag(event, true)" @dblclick="Prefs.resetWidth(true)"></div>
      <main class="stage" data-video-clip="">
        <Stage />
      </main>
      <div class="resizer resizer-right" title="ドラッグで幅を変える(ダブルクリックで元に戻す)" @mousedown="Prefs.drag(event, false)" @dblclick="Prefs.resetWidth(false)"></div>
      <aside class="side side-right">
        <PanelBox v-for="id in Layout.rightShown" :pid="id" :detached="false" />
        <div v-if="Layout.rightShown.mapC(_.isEmpty)" class="muted small empty-side">パネルはありません(上のバーの「パネル」で見せる・ここへドラッグする)</div>
      </aside>
    </div>
    <Settings />
    <PreCheck />
    <PanelMenu />
    <div v-for="n in Store.recordInvite" class="request record-invite">
      <div class="small"><b>{{ n }}</b> が全員の収録を始めました. 自分の分も録りますか？</div>
      <div class="row">
        <button class="primary" @click="Store.answerRecord(true)">● 録る</button>
        <button @click="Store.answerRecord(false)">録らない</button>
      </div>
    </div>
    <div class="toasts">
      <div class="toast" v-for="t in Store.toasts">{{ t }}</div>
    </div>
  </div>
</template>
