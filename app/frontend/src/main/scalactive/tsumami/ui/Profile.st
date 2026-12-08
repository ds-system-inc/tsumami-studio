<script lang="scala">
import scala.scalajs.js
import tsumami.tauri.Tauri
import Tauri.given
import tsumami.store.*

// プロフィール(ニックネーム・ID・秘密鍵の書き出しと読み込み)と友達(Friends). 1 つのパネルにまとめる
case class State(
    nick: RV[String] = RV(""),
    showKey: RV[Boolean] = RV(false),
    pass: RV[String] = RV(""),
    pass2: RV[String] = RV("")
)

def initState() = State()

def saveNick(s: State): Unit = {
  // 入力欄は保存してあるニックネームを表示する. 書き換えたときだけ s.nick に入る
  val nick = if (s.nick.v.trim.nonEmpty) s.nick.v.trim else Store.nickname.v
  Tauri.invoke[js.Any]("set_nickname", js.Dynamic.literal(nickname = nick)).onComplete {
    case scala.util.Success(_) => Store.nickname := nick; s.nick := ""; Store.toast("ニックネームを保存しました")
    case scala.util.Failure(e) => Store.error(e)
  }
}

/** コマンドの結果(やめたときは null) */
private def present(v: js.Any): Option[String] = Option.when(Fmt.has(v))(v.toString)

def exportKey(s: State): Unit =
  if (s.pass.v != s.pass2.v) Store.toast("確認のパスフレーズが一致しません")
  else
    Tauri.invoke[js.Any]("identity_export", js.Dynamic.literal(passphrase = s.pass.v)).onComplete {
      case scala.util.Success(v) =>
        present(v).foreach { p => s.pass := ""; s.pass2 := ""; Store.toast(s"秘密鍵を書き出しました: $p") }
      case scala.util.Failure(e) => Store.error(e)
    }

def importKey(s: State): Unit =
  Tauri.invoke[js.Any]("identity_import", js.Dynamic.literal(passphrase = s.pass.v)).onComplete {
    case scala.util.Success(v) =>
      present(v).foreach { id => Store.userId := id; s.pass := ""; s.pass2 := ""; Store.toast(s"ID を $id に置き換えました") }
    case scala.util.Failure(e) => Store.error(e)
  }
</script>

<template>
  <div class="panel">
    <h3>プロフィール・友達</h3>
    <div class="row">
      <input type="text" class="grow" placeholder="ニックネーム" :value="Store.nickname" @input="s.nick := Ev.value(event)" @keydown.enter="saveNick(s)">
      <button @click="saveNick(s)">保存</button>
    </div>
    <div class="muted mono id">{{ Store.userId }}</div>
    <button class="small link" @click="s.showKey := !s.showKey.v">秘密鍵の書き出し・読み込み</button>
    <template v-if="s.showKey">
      <div class="col">
        <div class="muted small">別の端末に ID を移すときに使います. 書き出したファイルはパスフレーズで暗号化されます</div>
        <input type="password" placeholder="パスフレーズ(8 文字以上)" v-model="s.pass">
        <input type="password" placeholder="パスフレーズの確認(書き出すとき)" v-model="s.pass2">
        <div class="row">
          <button class="grow" :disabled="s.pass.mapC(_.length < 8)" @click="exportKey(s)">書き出す</button>
          <button class="grow danger" :disabled="s.pass.mapC(_.isEmpty)" @click="importKey(s)">読み込む</button>
        </div>
        <div class="muted small">読み込むと、今の ID がファイルの ID に置き換わります(確認があります. 接続中はできません)</div>
      </div>
    </template>
    <Friends />
  </div>
</template>
