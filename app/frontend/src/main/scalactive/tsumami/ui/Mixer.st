<script lang="scala">
import tsumami.store.*

// ミキサー(チャネルごとのストリップ). 横型(スライダー)と縦型(ノブ・フェーダー)を切り替えられる(ui.json の mixer_view).
// 見出しの「設定」で、ミキサーの設定の保存と呼び出し(プリセット)、プロデューサーの操作を許可する相手を選ぶ
case class State(open: RV[String] = RV(""), name: RV[String] = RV(""), pick: RV[String] = RV(""))

def initState() = State()

def toggle(s: State, v: String): Unit = s.open := (if (s.open.v == v) "" else v)

/** 今の設定を名前を付けて保存する(同じ名前があれば上書きしてよいかを確かめる) */
def save(s: State): Unit = {
  val n = s.name.v.trim
  def go(): Unit = { Mix.savePreset(n); s.name := "" }
  if (n.isEmpty) ()
  else if (Mix.presets.v.contains(n)) Dialogs.confirm("ミキサーの設定の上書き", s"「$n」はすでにあります. 今の設定で上書きします.", "上書き")(go())
  else go()
}

def remove(s: State): Unit = {
  val p = s.pick.v
  if (p.nonEmpty) Dialogs.confirm("ミキサーの設定の削除", s"「$p」を削除します.", "削除") { Mix.deletePreset(p); s.pick := "" }
}

def peers: List[PeerRow] = Store.session.v.peers.filter(_.state == "connected")
</script>

<template>
  <div class="panel">
    <div class="row mixer-head">
      <h3 class="grow">ミキサー</h3>
      <button class="small primary" title="マイク・サーバーの配信(WHEP)のチャネルを足す(別のウィンドウで開き、足したら閉じる)" @click="Dialogs.open(Dialogs.AddAudio)">＋ 音声チャネル</button>
      <button v-if="Store.soloActive" class="small solo-clear" title="SOLO をすべて外す" @click="Store.clearSolo()">SOLO 解除</button>
      <button class="small" :class='s.open.mapC(v => if (v == "presets") "on" else "")' title="ミキサーの設定の保存と呼び出し" @click='toggle(s, "presets")'>プリセット</button>
      <button class="small" :class='s.open.mapC(v => if (v == "producers") "on" else "")' title="プロデューサーの操作(自分のマイクの入力・送信停止を相手が変える)を許可する相手" @click='toggle(s, "producers")'>遠隔の許可</button>
      <div class="seg" title="ミキサーの表示">
        <button class="small" :class='Prefs.mixerView.mapC(v => if (v == "list") "on" else "")' @click='Prefs.setMixerView("list")'>横型</button>
        <button class="small" :class='Prefs.mixerView.mapC(v => if (v == "console") "on" else "")' @click='Prefs.setMixerView("console")'>縦型</button>
      </div>
    </div>
    <WhepList />
    <div v-if='s.open.mapC(_ == "presets")' class="col mixer-sub">
      <div class="muted small">音量・パン・ミュート・エフェクト・ダッキングを保存します(SOLO・送信停止は除く). マイクはデバイスと端子、プレイヤーは名前、相手のチャネルは相手と名前で対応づけます</div>
      <div class="row">
        <select class="grow" v-model="s.pick">
          <option value="">呼び出す設定を選ぶ</option>
          <option v-for="n in Mix.presets" :value="n">{{ n }}</option>
        </select>
        <button class="primary small" :disabled='s.pick.mapC(_.isEmpty)' @click="Mix.loadPreset(s.pick.v)">呼び出す</button>
        <button class="small" title="選んだ設定を削除" :disabled='s.pick.mapC(_.isEmpty)' @click="remove(s)">削除</button>
      </div>
      <div class="row">
        <input type="text" class="grow" placeholder="名前" v-model="s.name" @keydown.enter="save(s)">
        <button class="small" @click="save(s)">今の設定を保存</button>
      </div>
    </div>
    <div v-if='s.open.mapC(_ == "producers")' class="col mixer-sub">
      <div class="muted small">許可した相手は、あなたのマイクの入力の音量・送信停止を変えられます(変えられたら知らせます). 許可していない相手から頼まれたときは確認を出します</div>
      <label v-for="p in Store.session.mapC(_ => peers)" class="small"><input type="checkbox" :checked="Mix.allowed.mapC(_.contains(p.userId))" @change="Mix.setAllowed(p.userId, Ev.checked(event))"> {{ p.nickname }} <span class="muted mono">{{ p.userId.take(12) }}</span></label>
      <div v-if="Store.session.mapC(_ => peers.isEmpty)" class="muted small">つながっている相手はいません</div>
    </div>
    <div v-if='Prefs.mixerView.mapC(_ == "list")' class="col">
      <Strip v-for="r in Store.strips" :row="r" />
    </div>
    <div v-if='Prefs.mixerView.mapC(_ == "console")' class="console">
      <ConsoleStrip v-for="r in Store.strips" :row="r" />
    </div>
    <div v-if="Store.strips.mapC(_.isEmpty)" class="muted">チャネルはまだありません</div>
  </div>
</template>
