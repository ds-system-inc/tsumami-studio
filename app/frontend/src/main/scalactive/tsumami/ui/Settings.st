<script lang="scala">
import org.scalajs.dom
import tsumami.store.*

case class State(subs: Subs = Subs())

def initState() = State()

def mounted(s: State): Unit =
  // キーを待っている間は、次に押したキーを割り当てる(Esc でやめる、Backspace で「なし」)
  s.subs.on[dom.KeyboardEvent](dom.window, "keydown", capture = true) { e =>
    val id = Shortcuts.capturing.v
    if (id.nonEmpty) {
      e.preventDefault()
      e.stopPropagation()
      if (e.key == "Escape") Shortcuts.capturing := ""
      else if (e.key == "Backspace" || e.key == "Delete") { Shortcuts.set(id, ""); Shortcuts.capturing := "" }
      else {
        val k = Shortcuts.keyOf(e)
        if (k.nonEmpty) { Shortcuts.set(id, k); Shortcuts.capturing := "" }
      }
    }
  }

def unmounted(s: State): Unit = s.subs.close()

def label(c: String, id: String): String =
  if (c == id) "キーを押してください…" else Shortcuts.label(id)

def close(): Unit = { Shortcuts.capturing := ""; Prefs.settingsOpen := false }
</script>

<template>
  <div v-if="Prefs.settingsOpen" class="modal-bg" @click="close()">
    <div class="modal panel col" @click="event.stopPropagation()">
      <div class="row">
        <b class="grow">キーボードショートカット</b>
        <button class="icon" title="閉じる" @click="close()">×</button>
      </div>
      <div class="muted small">ボタンを押してから、割り当てるキーを押してください(Esc でやめる、Backspace で「なし」). 文字の入力中は、⌃・⌥・⌘ の付いたキーだけが効きます. SE はパネルの 1〜9 キーで鳴らせます</div>
      <div class="shortcut-list">
        <div v-for="a in Prefs.shortcuts.mapC(_ => Shortcuts.actions)" class="row">
          <span class="grow">{{ a.label }}</span>
          <button class="key-btn mono" @click="Shortcuts.capturing := a.id">{{ Shortcuts.capturing.mapC(c => label(c, a.id)) }}</button>
        </div>
      </div>
      <div class="row">
        <button @click="Shortcuts.reset()">既定に戻す</button>
        <span class="grow"></span>
        <button class="primary" @click="close()">閉じる</button>
      </div>
    </div>
  </div>
</template>
