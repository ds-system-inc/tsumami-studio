<script lang="scala">
import scala.scalajs.js
import tsumami.tauri.Tauri
import Tauri.given
import tsumami.store.*

case class Tile(source: String, label: String, localId: Option[Int])
case class State()

def initState() = State()

def tiles(s: SessionRow): List[Tile] = Store.sources(s, _ == "video").map(Tile.apply.tupled)

def audioOnly(s: SessionRow): List[PeerRow] = s.peers.filter(p => !p.channels.exists(_.kind == "video"))

def addTest(): Unit =
  Tauri.invoke[Int]("video_add", js.Dynamic.literal(source = js.Dynamic.literal(`type` = "test_pattern"), label = "テスト映像")).failed.foreach(Store.error)

def remove(id: Int): Unit = Tauri.fire("channel_remove", js.Dynamic.literal(id = id))
</script>

<template>
  <div class="stage-inner">
    <div class="toolbar panel">
      <div class="row">
        <button class="icon" :title='Prefs.videosMin.mapC(m => if (m) "映像の一覧を広げる" else "映像の一覧をたたむ(配信を広く使う)")' @click="Prefs.toggleVideos()">{{ Prefs.videosMin.mapC(m => if (m) "▸" else "▾") }}</button>
        <b class="grow">映像<span v-if="Prefs.videosMin" class="muted small"> {{ Store.session.mapC(c => tiles(c).size.toString) }} 本</span></b>
        <button @click="Dialogs.open(Dialogs.AddVideo)">映像チャネルを追加…</button>
        <button v-if="Store.dev" @click="addTest()">テスト映像</button>
      </div>
    </div>

    <div v-if="Prefs.videosMin.mapC(!_)" class="grid">
      <div class="video-tile" v-for="t in Store.session.mapC(tiles)" :data-video-source="t.source">
        <span class="label">{{ t.label }}</span>
        <button v-if="t.localId.nonEmpty" class="icon tile-close" title="削除(このチャネルを消す)" @click='Dialogs.confirm("チャネルの削除", "この映像チャネルを削除します.", "削除")(remove(t.localId.get))'>×</button>
      </div>
      <div class="peer-card" v-for="p in Store.session.mapC(audioOnly)">
        <b>{{ p.nickname }}</b>
        <span class="muted small">映像なし</span>
      </div>
    </div>
    <Broadcast />
    <div v-if="Store.session.mapC(s => tiles(s).isEmpty && s.peers.isEmpty)" class="empty-stage">
      <div class="col center">
        <b>映像はまだありません</b>
        <span class="muted">「映像チャネルを追加…」からカメラ・画面・ウィンドウを選べます. 会議に参加すると相手の映像もここに並びます</span>
      </div>
    </div>
  </div>
</template>
