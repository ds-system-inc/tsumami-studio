<script lang="scala">
import scala.scalajs.js
import tsumami.tauri.Tauri
import Tauri.given
import tsumami.store.*

// チャット
case class State(
    chat: RV[String] = RV("")
)

def initState() = State()

def sendChat(s: State): Unit = if (s.chat.v.trim.nonEmpty) {
  Store.sendChat(s.chat.v)
  s.chat := ""
}
</script>

<template>
  <div class="panel chat">
    <h3>チャット</h3>
    <div class="chat-log">
      <div v-for="m in Store.chat"><span class="muted mono small">{{ m.mapC(_.take(5)) }}</span> {{ m.mapC(_.drop(6)) }}</div>
    </div>
    <div class="row">
      <input type="text" class="grow" v-model="s.chat" @keydown.enter="sendChat(s)">
      <button @click="sendChat(s)">送信</button>
    </div>
  </div>
</template>
