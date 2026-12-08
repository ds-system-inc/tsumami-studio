<script lang="scala">
import scala.scalajs.js
import tsumami.tauri.Tauri
import Tauri.given
import tsumami.store.*

// 参加前のチェック: マイク(メーター・試し録り・ループバック)・スピーカー(試験音)・カメラ(プレビュー)・回線(往復時間・NAT・上り)
case class State(
    inputs: RV[List[String]] = RV(Nil),
    mic: RV[String] = RV(""),
    micOn: RV[Boolean] = RV(false),
    micVerdict: RV[String] = RV(""),
    micMessage: RV[String] = RV(""),
    recording: RV[Option[Double]] = RV(None),
    playing: RV[Boolean] = RV(false),
    loopback: RV[Boolean] = RV(false),
    cameras: RV[List[(Int, String)]] = RV(Nil),
    camera: RV[String] = RV(""),
    camOn: RV[Boolean] = RV(false),
    target: RV[String] = RV(""),
    netBusy: RV[Boolean] = RV(false),
    net: RV[Option[js.Dynamic]] = RV(None),
    joining: RV[Boolean] = RV(false)
)

def initState() = State()

def mounted(s: State): Unit = {
  Check.listen()
  watch(Check.open, immediate = true) { (o, _) => if (o) opened(s) }
}

/** 開いたとき: デバイスの一覧を読み、調べる相手(招待リンク・接続先)を入れる */
def opened(s: State): Unit = {
  s.net := None
  s.target := (if (Check.link.v.nonEmpty) Check.link.v else if (Store.session.v.serverUrl.nonEmpty) Store.session.v.serverUrl else Store.serverUrl.v)
  Tauri.invoke[js.Dynamic]("audio_devices").foreach(d => s.inputs := d.inputs.asInstanceOf[js.Array[String]].toList)
  Tauri.invoke[js.Dynamic]("video_sources").foreach { v =>
    val cams = v.cameras.asInstanceOf[js.Array[js.Dynamic]].toList.map(c => (c.id.asInstanceOf[Int], c.name.asInstanceOf[String]))
    s.cameras := cams
    if (s.camera.v.isEmpty) cams.headOption.foreach(c => s.camera := c._1.toString)
  }
  startMic(s)
}

def startMic(s: State): Unit = {
  val ch = Tauri.channel[js.Dynamic] { e =>
    s.micVerdict := Fmt.str(e.verdict)
    s.micMessage := Fmt.str(e.message)
    s.recording := Fmt.num(e.recording)
    s.playing := Fmt.bool(e.playing)
    s.loopback := Fmt.bool(e.loopback)
  }
  s.micVerdict := "waiting"
  s.micMessage := "何か話してみてください"
  Tauri.invoke[String]("precheck_mic_start", js.Dynamic.literal(device = s.mic.v, onEvent = ch)).onComplete {
    case scala.util.Success(_) => s.micOn := true
    case scala.util.Failure(e) =>
      s.micOn := false
      s.micVerdict := "silent"
      s.micMessage := s"マイクを開けません: ${Tauri.errorMessage(e)}"
  }
}

def micMode(mode: String): Unit = Tauri.fire("precheck_mic_mode", js.Dynamic.literal(mode = mode))

def startCamera(s: State): Unit = s.camera.v.toIntOption.foreach { i =>
  Tauri.invoke[js.Any]("precheck_camera_start", js.Dynamic.literal(index = i)).onComplete {
    case scala.util.Success(_) => s.camOn := true
    case scala.util.Failure(e) => s.camOn := false; Store.error(e)
  }
}

def stopCamera(s: State): Unit = { Tauri.fire("precheck_camera_stop"); s.camOn := false }

def checkNet(s: State): Unit = {
  s.netBusy := true
  s.net := None
  Tauri.invoke[js.Dynamic]("precheck_network", js.Dynamic.literal(target = s.target.v.trim)).onComplete { r =>
    s.netBusy := false
    r.foreach(v => s.net := Some(v))
    r.failed.foreach(Store.error)
  }
}

def close(s: State): Unit = {
  Tauri.fire("precheck_close")
  s.micOn := false
  s.camOn := false
  s.loopback := false
  Check.link := ""
  Check.open := false
}

def join(s: State): Unit = {
  val link = Check.link.v
  s.joining := true
  Tauri.invoke[js.Any]("session_join_link", js.Dynamic.literal(link = link)).onComplete { r =>
    s.joining := false
    r.failed.foreach(Store.error)
    if (r.isSuccess) close(s)
  }
}


/** 判定の色(良・注意・悪) */
def micClass(v: String): String = Fmt.level(v match {
  case "quiet" | "waiting" => "warn"
  case other               => other
})

def netClass(g: String): String = Fmt.level(g)

def netGradeLabel(g: String): String = g match {
  case "good" => "良い"
  case "warn" => "注意"
  case _      => "難しい(TURN が要る)"
}

def natLabel(n: String): String = n match {
  case "open"      => "NAT なし(公開アドレス)"
  case "lan"       => "同じ LAN の中"
  case "cone"      => "宛先によらず同じ割り当て(直接つながりやすい)"
  case "symmetric" => "宛先ごとに変わる割り当て(対称 NAT)"
  case "unknown"   => "はっきりしない"
  case "blocked"   => "UDP が通らない"
  case _           => "-"
}

def num(v: js.Dynamic, f: String): Option[Double] = Fmt.num(v.selectDynamic(f))

def str(v: js.Dynamic, f: String): String = Fmt.str(v.selectDynamic(f))

def ms(v: Option[Double]): String = v.map(Fmt.ms).getOrElse("-")

def kbps(v: Option[Double]): String = v.map(k => s"約 ${Fmt.rate(k)}").getOrElse("測れませんでした")

def turnLabel(v: js.Dynamic): String = {
  val t = v.turn
  if (!Fmt.has(t)) "設定なし" else if (t.asInstanceOf[Boolean]) "届きます" else "届きません"
}

def advice(v: js.Dynamic): List[String] = Fmt.arr(v.advice).map(a => Fmt.str(a))
</script>

<template>
  <div v-if="Check.open" class="modal-bg precheck-bg">
    <div class="precheck col">
      <div class="pc-sec row">
        <b class="grow">参加前のチェック</b>
        <button class="icon" title="閉じる" @click="close(s)">×</button>
      </div>

      <div v-if="Check.link.mapC(_.nonEmpty)" class="pc-sec col">
        <div>招待リンクの会議: ホスト <span class="mono">{{ Check.link.mapC(l => Check.describe(l)._1) }}</span> / ルーム <b>{{ Check.link.mapC(l => Check.describe(l)._2) }}</b></div>
        <div class="muted small">参加すると、相手にニックネーム・ID・IP アドレスが伝わり、送信中のマイク・映像が届きます. 知らない相手からのリンクなら参加しないでください</div>
      </div>

      <div class="pc-sec col">
        <b>マイク</b>
        <div class="row">
          <select class="grow" v-model="s.mic" @change="startMic(s)">
            <option value="">既定のマイク</option>
            <option v-for="d in s.inputs" :value="d">{{ d }}</option>
          </select>
        </div>
        <canvas class="meter" data-meter="check:mic"></canvas>
        <div class="issue small" :class="s.micVerdict.mapC(micClass)">{{ s.micMessage }}</div>
        <div class="row">
          <button :disabled="s.recording.mapC(_.nonEmpty)" @click='micMode("record")'>{{ s.recording.mapC(r => r.map(p => f"録音中… ${p * 100}%.0f%%").getOrElse("3 秒録って再生")) }}</button>
          <button v-if="s.loopback.mapC(!_)" @click='micMode("loopback")' title="ヘッドホンで使ってください(スピーカーだとハウリングします)">自分の声を聞く</button>
          <button v-if="s.loopback" class="primary" @click='micMode("meter")'>声を聞くのをやめる</button>
          <span v-if="s.playing" class="muted small">再生しています…</span>
        </div>
      </div>

      <div class="pc-sec col">
        <b>スピーカー</b>
        <div class="row">
          <button @click='Tauri.fire("precheck_tone")'>試験音を鳴らす</button>
          <span class="muted small grow">出力のパネルで選んだデバイスから、ド・ミ・ソが鳴ります</span>
        </div>
      </div>

      <div class="pc-sec col">
        <b>カメラ</b>
        <div v-if="s.cameras.mapC(_.isEmpty)" class="muted small">カメラが見つかりません</div>
        <div v-if="s.cameras.mapC(_.nonEmpty)" class="row">
          <select class="grow" v-model="s.camera" @change="if (s.camOn.v) startCamera(s)">
            <option v-for="c in s.cameras" :value="c._1.toString">{{ c._2 }}</option>
          </select>
          <button v-if="s.camOn.mapC(!_)" @click="startCamera(s)">映す</button>
          <button v-if="s.camOn" @click="stopCamera(s)">止める</button>
        </div>
      </div>
      <div v-if="s.camOn" class="video-tile pc-preview" data-video-source="check:camera"></div>

      <div class="pc-sec col">
        <b>回線</b>
        <div class="row">
          <input type="text" class="grow mono" placeholder="ws://ホスト:ポート/ws か 招待リンク" v-model="s.target">
          <button class="primary" :disabled="s.netBusy" @click="checkNet(s)">{{ s.netBusy.mapC(b => if (b) "調べています…" else "調べる") }}</button>
        </div>
        <div class="muted small">補助サーバー(ホスト)と TURN に、往復時間と NAT の種類を聞き、上りの帯域の目安を測ります(数秒)</div>
        <div v-for="v in s.net.mapC(_.toList)" class="col">
          <div class="issue" :class='netClass(str(v, "grade"))'><b>{{ netGradeLabel(str(v, "grade")) }}</b></div>
          <div class="col small">
            <div class="row kv"><span class="muted">往復時間</span><span>{{ ms(num(v, "rtt_ms")) }}(ばらつき {{ ms(num(v, "rtt_spread_ms")) }})</span></div>
            <div class="row kv"><span class="muted">NAT</span><span>{{ natLabel(str(v, "nat")) }}</span></div>
            <div class="row kv"><span class="muted">外から見たアドレス</span><span class="mono">{{ str(v, "mapped") }}</span></div>
            <div class="row kv"><span class="muted">上りの目安</span><span>{{ kbps(num(v, "uplink_kbps")) }}</span></div>
            <div class="row kv"><span class="muted">TURN</span><span>{{ turnLabel(v) }}</span></div>
          </div>
          <ul class="pc-advice small">
            <li v-for="a in advice(v)">{{ a }}</li>
          </ul>
        </div>
      </div>

      <div class="pc-sec col">
        <label class="small"><input type="checkbox" :checked="Check.auto" @change="Check.setAuto(Ev.checked(event))"> 招待リンクから入るときに、毎回この画面を出す</label>
        <div class="row">
          <span class="grow"></span>
          <button @click="close(s)">{{ Check.link.mapC(l => if (l.nonEmpty) "やめる" else "閉じる") }}</button>
          <button v-if="Check.link.mapC(_.nonEmpty)" class="primary" :disabled="s.joining" @click="join(s)">参加する</button>
        </div>
      </div>
    </div>
  </div>
</template>
