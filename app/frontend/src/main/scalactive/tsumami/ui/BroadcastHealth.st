<script lang="scala">
import scala.scalajs.js
import tsumami.tauri.Tauri
import Tauri.given
import tsumami.store.*

/** 問題 1 つ. level は ok・info・warn・bad */
case class HIssue(level: String, text: String)
/** 送り先 1 つの状態. app・server は(項目, 値)の並び */
case class HRow(pid: String, name: String, kind: String, level: String, issues: List[HIssue], app: List[(String, String)], server: List[(String, String)])

case class State(
    rows: RV[List[HRow]] = RV(Nil),
    subs: Subs = Subs()
)

def initState() = State()

// 配信の状態は、このパネルが見えている間だけ 1 秒ごとに読む(サーバーへの問い合わせは送り先ごとに 2 秒ごと)
def mounted(s: State): Unit = {
  poll(s)
  s.subs.every(1000, "health")(poll(s))
}

def unmounted(s: State): Unit = s.subs.close()

def has(v: js.Dynamic): Boolean = Fmt.has(v)
def str(v: js.Dynamic): String = if (has(v)) v.toString else ""
def num(v: js.Dynamic): Double = Fmt.num(v).getOrElse(0.0)

def poll(s: State): Unit =
  Tauri.invoke[js.Array[js.Dynamic]]("broadcast_health").foreach { a =>
    val v = a.toList.map(row)
    if (v != s.rows.v) s.rows := v
  }

def iceLabel(ice: String): String = ice match {
  case "new"          => "準備中"
  case "checking"     => "確認中"
  case "connected"    => "接続"
  case "completed"    => "接続(確定)"
  case "disconnected" => "切断"
  case other          => other
}

def row(o: js.Dynamic): HRow = {
  val e = if (has(o.enc)) o.enc else js.Dynamic.literal()
  val app = List.newBuilder[(String, String)]
  app += "映像の出力" -> s"${Fmt.rate(num(e.out_kbps))}(目標 ${num(e.target_kbps).toInt} kbps)"
  app += "フレームレート" -> f"${num(e.out_fps)}%.1f fps(目標 ${num(e.target_fps).toInt} fps)"
  app += "符号化" -> f"平均 ${num(e.encode_ms)}%.1f ms・最大 ${num(e.encode_max_ms)}%.1f ms"
  app += "捨てたフレーム" -> s"${num(e.dropped).toLong}(直近 2 秒 ${num(e.dropped_recent).toLong})"
  if (has(o.queue)) app += "送信待ち" -> s"${num(o.queue).toLong} フレーム"
  app += "レイヤー" -> (if (num(o.layers) <= 1) "1 つ(サイマルキャストなし)" else s"${num(o.layers).toInt} つ")
  if (has(o.whip)) {
    val w = o.whip
    val loss = if (has(w.loss)) f"・損失 ${num(w.loss) * 100}%.1f%%" else ""
    val rtt = if (has(w.rtt_ms)) s"・往復 ${Fmt.ms(num(w.rtt_ms))}" else ""
    app += "WHIP の接続" -> s"ICE ${iceLabel(str(w.ice))}$loss$rtt"
    app += "再送・キーフレームの要求" -> s"${num(w.nacks).toLong} 回・${num(w.plis).toLong} 回"
  }
  app += "つなぎ直し" -> s"${num(o.reconnects).toInt} 回"

  val server = List.newBuilder[(String, String)]
  val sv = o.server
  if (has(sv) && has(sv.status) && Fmt.bool(sv.status.live)) {
    val st = sv.status
    val v = st.video
    server += "受けている映像" -> f"${num(v.bitrate_kbps).toInt} kbps・${num(v.fps)}%.1f fps・${num(v.width).toInt}×${num(v.height).toInt}"
    server += "受けている音声" -> Fmt.rate(num(st.audio_kbps))
    server += "欠けて届いたフレーム" -> f"${num(st.stats.gaps).toLong}%d(直近 ${num(sv.gaps_recent).toLong}%d)・損失 ${num(st.stats.loss_permille) / 10}%.1f%%"
    server += "キーフレームの間隔" -> Fmt.ms(num(st.stats.keyframe_interval_ms))
    server += "視聴者" -> s"WHEP ${num(st.viewers.whep).toInt} 人・LL-HLS ${num(st.viewers.hls).toInt} 人"
    if (has(o.delay_ms)) server += "遅れの目安" -> Fmt.ms(num(o.delay_ms))
    server += "サーバー録画" -> (if (Fmt.bool(st.recording)) "録画中" else "していない")
    Fmt.arr(st.renditions).foreach { r =>
      val t = r.transcode
      val state =
        if (!has(t)) ""
        else if (Fmt.bool(t.active)) f"・変換中 ${num(t.fps)}%.0f fps・遅れ ${Fmt.ms(num(t.delay_ms))}"
        else "・見ている人なし"
      server += s"画質 ${str(r.id)}" -> s"${num(r.height).toInt}p ${num(r.bitrate_kbps).toInt} kbps・${num(r.viewers).toInt} 件$state"
    }
  }
  val issues = Fmt.arr(o.issues).map(i => HIssue(str(i.level), str(i.text)))
  HRow(str(o.id), str(o.name), str(o.kind), str(o.level), issues, app.result(), server.result())
}
</script>

<template>
  <div class="panel health">
    <h3>配信の状態</h3>
    <div class="col">
      <span v-if="s.rows.mapC(_.isEmpty)" class="muted small">配信している送り先はありません</span>
      <div v-for="r in s.rows" class="card col">
        <div class="row">
          <span class="dot" :class="Fmt.level(r.level)"></span>
          <span class="kind">{{ r.kind.toUpperCase }}</span>
          <b class="grow ellipsis">{{ r.name }}</b>
        </div>
        <div v-for="i in r.issues" class="small issue" :class="Fmt.level(i.level)">{{ i.text }}</div>
        <div class="small muted">アプリ</div>
        <div v-for="kv in r.app" class="row small kv"><span class="muted">{{ kv._1 }}</span><span class="grow mono">{{ kv._2 }}</span></div>
        <template v-if="r.server.nonEmpty">
          <div class="small muted">サーバー</div>
          <div v-for="kv in r.server" class="row small kv"><span class="muted">{{ kv._1 }}</span><span class="grow mono">{{ kv._2 }}</span></div>
        </template>
      </div>
    </div>
  </div>
</template>
