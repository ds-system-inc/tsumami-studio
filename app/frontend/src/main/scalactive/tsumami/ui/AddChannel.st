<script lang="scala">
import scala.scalajs.js
import org.scalajs.dom
import tsumami.tauri.Tauri
import Tauri.given
import tsumami.store.*

// 音声チャネルを追加(マイク・テスト音・サーバーの配信). 追加のウィンドウで開き、追加できたら閉じる(Dialogs).
// オーディオインターフェイスは、使う端子(1 本のモノラル・2 本のステレオ)を選べる. 同じデバイスの別の端子を、別のチャネルにできる.
// サーバーの配信(WHEP): tsumami-server の配信(ブラウザーから参加したゲストなど)を、映像と音声のチャネルにする(使っているものの一覧は WhepList)

case class State(
    inputs: RV[List[(String, Int)]] = RV(Nil),
    mic: RV[String] = RV(""),
    pick: RV[String] = RV(""),
    label: RV[String] = RV("マイク"),
    whepUrl: RV[String] = RV(""),
    whepToken: RV[String] = RV(""),
    whepLabel: RV[String] = RV(""),
    busy: RV[Boolean] = RV(false)
)

def initState() = State()

def mounted(s: State): Unit = reload(s)

/** 追加する. できたらウィンドウを閉じる(できなければ理由を出して残す) */
def run(s: State, cmd: String, args: js.Object): Unit = if (!s.busy.v) {
  s.busy := true
  Tauri.invoke[js.Any](cmd, args).onComplete { r =>
    s.busy := false
    r.failed.foreach(Store.error)
    if (r.isSuccess) Dialogs.done()
  }
}

def addWhep(s: State): Unit =
  run(s, "whep_add", js.Dynamic.literal(input = s.whepUrl.v, token = s.whepToken.v, label = s.whepLabel.v))

def reload(s: State): Unit =
  Tauri.invoke[js.Dynamic]("audio_devices").foreach { d =>
    val names = d.inputs.asInstanceOf[js.Array[String]].toList
    val chs = d.input_channels.asInstanceOf[js.Array[Int]].toList
    s.inputs := names.zipAll(chs, "", 1)
  }

/** 選んだデバイスの端子の数(既定のマイクは既定のデバイスの数) */
def channels(s: State, inputs: List[(String, Int)], mic: String): Int =
  inputs.find(_._1 == mic).map(_._2).getOrElse(if (mic.isEmpty) inputs.headOption.map(_._2).getOrElse(1) else 1)

/** 端子の選択肢(値, 表示): 空はすべての平均、`m:n` はモノラル、`s:l:r` はステレオ(0 始まり) */
def picks(n: Int): List[(String, String)] =
  if (n <= 1) Nil
  else
    ("", "すべての端子(モノラルに混ぜる)") :: (0 until n).toList.map(i => (s"m:$i", s"端子 ${i + 1}(モノラル)")) ++
      (0 until n - 1 by 2).toList.map(i => (s"s:$i:${i + 1}", s"端子 ${i + 1}-${i + 2}(ステレオ)"))

def pickJs(v: String): js.Any = v.split(":").toList match {
  case List("m", c)    => js.Dynamic.literal(`type` = "mono", ch = c.toInt)
  case List("s", l, r) => js.Dynamic.literal(`type` = "stereo", l = l.toInt, r = r.toInt)
  case _               => js.Dynamic.literal(`type` = "mix")
}

def addMic(s: State): Unit = {
  val label = picks(channels(s, s.inputs.v, s.mic.v)).find(_._1 == s.pick.v).filter(_._1.nonEmpty) match {
    case Some(_) if s.label.v == "マイク" => s"マイク ${s.pick.v.split(":").drop(1).map(_.toInt + 1).mkString("-")}"
    case _                               => s.label.v
  }
  run(s, "audio_add_mic", js.Dynamic.literal(device = s.mic.v, pick = pickJs(s.pick.v), label = label))
}

def addTone(s: State): Unit = run(s, "audio_add_tone", js.Dynamic.literal(label = "テストトーン"))
</script>

<template>
  <div class="panel">
    <div class="row">
      <h3 class="grow">音声チャネルを追加</h3>
      <button class="icon" title="デバイスを読み直す" @click="reload(s)">↻</button>
    </div>
    <div class="col">
      <select v-model="s.mic" @change='s.pick := ""'>
        <option value="">既定のマイク</option>
        <option v-for="d in s.inputs" :value="d._1">{{ d._1 }}{{ if (d._2 > 2) s"(${d._2} 入力)" else "" }}</option>
      </select>
      <select v-if="s.inputs.mapC(i => picks(channels(s, i, s.mic.v)).nonEmpty)" v-model="s.pick" title="使う端子. 同じデバイスの別の端子を、別のチャネルにできる">
        <option v-for="p in s.mic.mapC(m => picks(channels(s, s.inputs.v, m)))" :value="p._1">{{ p._2 }}</option>
      </select>
      <div class="row">
        <input type="text" class="grow" v-model="s.label">
        <button class="primary" :disabled="s.busy" @click="addMic(s)">マイク</button>
        <button v-if="Store.dev" :disabled="s.busy" @click="addTone(s)">テスト音</button>
      </div>
    </div>
    <h3 class="whep-head">サーバーの配信(WHEP)</h3>
    <div class="col whep-inputs">
      <input type="text" placeholder="WHEP の URL(視聴トークン付きの URL・JSON もそのまま貼れる)" v-model="s.whepUrl" @keydown.enter="if (s.whepUrl.v.trim.nonEmpty) addWhep(s)">
      <div class="row">
        <input type="password" class="grow" placeholder="視聴トークン(URL に入っていれば不要)" v-model="s.whepToken">
        <input type="text" class="grow" placeholder="名前(ゲスト)" v-model="s.whepLabel">
        <button class="primary" :disabled='s.whepUrl.mapC(_.trim.isEmpty)' @click="addWhep(s)">追加</button>
      </div>
      <div class="muted small">映像と音声のチャネルになり、ミキサー・シーンで使えます. 切れたら自動でつなぎ直します(つないでいるものはミキサーのパネルに出ます). 追加すると、このウィンドウは閉じます</div>
    </div>
  </div>
</template>
