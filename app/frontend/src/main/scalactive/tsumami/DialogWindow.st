<script lang="scala">
import tsumami.store.*
import tsumami.ui.*

// 追加のウィンドウ(`?dialog=<種類>`). 追加できたら閉じる(Dialogs.done)
def mounted(): Unit = Store.init()
</script>

<template>
  <div class="panel-window dialog-window">
    <AddVideo v-if="Layout.dialog.contains(Dialogs.AddVideo)" />
    <AddChannel v-if="Layout.dialog.contains(Dialogs.AddAudio)" />
    <div class="toasts">
      <div class="toast" v-for="t in Store.toasts">{{ t }}</div>
    </div>
  </div>
</template>
