<script lang="scala">
import scala.scalajs.js
import tsumami.tauri.Tauri
import Tauri.given
import tsumami.store.*

// 映像チャネルを追加(カメラ・画面・ウィンドウ). 追加のウィンドウで開き、追加できたら閉じる
case class Target(id: Int, name: String)

case class State(
    cameras: RV[List[Target]] = RV(Nil),
    screens: RV[List[Target]] = RV(Nil),
    windows: RV[List[Target]] = RV(Nil),
    camera: RV[String] = RV(""),
    screen: RV[String] = RV(""),
    window: RV[String] = RV(""),
    region: RV[String] = RV(""),
    busy: RV[Boolean] = RV(false),
    // 画面収録の許可がない(macOS. ほかのアプリのウィンドウが一覧に出ない)
    denied: RV[Boolean] = RV(false)
)

def initState() = State()

def mounted(s: State): Unit = reload(s)

def targets(v: js.Any): List[Target] =
  v.asInstanceOf[js.Array[js.Dynamic]].toList.map(t => Target(t.id.asInstanceOf[Int], t.name.asInstanceOf[String]))

def reload(s: State): Unit =
  Tauri.invoke[js.Dynamic]("video_sources").foreach { v =>
    s.cameras := targets(v.cameras)
    s.screens := targets(v.screens)
    s.windows := targets(v.windows)
    s.denied := !v.screenAllowed.asInstanceOf[Boolean]
    if (s.camera.v.isEmpty) s.cameras.v.headOption.foreach(t => s.camera := t.id.toString)
    if (s.screen.v.isEmpty) s.screens.v.headOption.foreach(t => s.screen := t.id.toString)
    if (s.window.v.isEmpty) s.windows.v.headOption.foreach(t => s.window := t.id.toString)
  }

/** 追加する. できたらウィンドウを閉じる(できなければ理由を出して残す) */
def add(s: State, source: js.Object, label: String): Unit = if (!s.busy.v) {
  s.busy := true
  Tauri.invoke[Int]("video_add", js.Dynamic.literal(source = source, label = label)).onComplete { r =>
    s.busy := false
    r.failed.foreach(Store.error)
    if (r.isSuccess) Dialogs.done()
  }
}

def addCamera(s: State): Unit =
  add(s, js.Dynamic.literal(`type` = "camera", index = s.camera.v.toIntOption.getOrElse(0)), "カメラ")

def addScreen(s: State): Unit = {
  // 範囲: "x,y,幅,高さ"(画面の画素). 空なら画面全体
  val region = s.region.v.split(",").map(_.trim.toIntOption).toList match {
    case List(Some(x), Some(y), Some(w), Some(h)) => js.Array(x, y, w, h)
    case _                                         => null
  }
  add(s, js.Dynamic.literal(`type` = "screen", monitor = s.screen.v.toIntOption.getOrElse(0), region = region), if (region == null) "画面" else "画面(範囲)")
}

def addWindow(s: State): Unit = {
  val name = s.windows.v.find(_.id.toString == s.window.v).map(_.name.take(24)).getOrElse("ウィンドウ")
  add(s, js.Dynamic.literal(`type` = "window", id = s.window.v.toIntOption.getOrElse(0)), name)
}
</script>

<template>
  <div class="panel add-video">
    <div class="row">
      <h3 class="grow">映像チャネルを追加</h3>
      <button class="icon" title="カメラ・画面・ウィンドウを読み直す" @click="reload(s)">↻</button>
    </div>
    <div class="row">
      <span class="lbl">カメラ</span>
      <select class="grow" v-model="s.camera"><option v-for="t in s.cameras" :value="t.id.toString">{{ t.name }}</option></select>
      <button class="primary" :disabled="s.busy" @click="addCamera(s)">追加</button>
    </div>
    <div class="row">
      <span class="lbl">画面</span>
      <select class="grow" v-model="s.screen"><option v-for="t in s.screens" :value="t.id.toString">{{ t.name }}</option></select>
      <input type="text" class="region mono" placeholder="範囲 x,y,幅,高さ(空なら全体)" v-model="s.region">
      <button class="primary" :disabled="s.busy" @click="addScreen(s)">追加</button>
    </div>
    <div class="row">
      <span class="lbl">ウィンドウ</span>
      <select class="grow" v-model="s.window"><option v-for="t in s.windows" :value="t.id.toString">{{ t.name }}</option></select>
      <button class="primary" :disabled="s.busy" @click="addWindow(s)">追加</button>
    </div>
    <div v-if="s.denied" class="warn small">画面収録が許可されていないため、ほかのアプリのウィンドウが出ません. システム設定 &gt; プライバシーとセキュリティ &gt; 画面収録とシステムオーディオ録音 でこのアプリを許可し、アプリを起動し直してください</div>
    <div class="muted small">追加すると、このウィンドウは閉じます</div>
  </div>
</template>
