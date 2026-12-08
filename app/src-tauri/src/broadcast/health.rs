//! 配信の状態(パネル「配信の状態」). 送り先ごとに、アプリ側(符号化・送信・WHIP の接続)とサーバー側
//! (tsumami-server の `GET /whip/{stream}/status`)の数をまとめ、問題を [`diagnose`] で判定する.
//!
//! - サーバーの状態は配信している間だけ、送り先ごとのスレッドが 2 秒ごとに読む([`super::output`])
//! - 判定は数だけを見る純粋な関数. 色(`ok`・`info`・`warn`・`bad`)と日本語の短い説明を返す

use serde::Serialize;
use tsumami_broadcast::status::ServerStatus;
use tsumami_broadcast::whip::WhipStats;

/// 符号化の様子(直近 2 秒)
#[derive(Debug, Clone, Default, Serialize)]
pub struct EncStats {
    /// 目標のビットレート(kbps)とフレームレート
    pub target_kbps: u32,
    pub target_fps: u32,
    /// 出てきた映像の量(kbps)とフレームレート
    pub out_kbps: f64,
    pub out_fps: f64,
    /// 1 フレームの符号化(縮小を含む)の平均と最大(ミリ秒)
    pub encode_ms: f64,
    pub encode_max_ms: f64,
    /// エンコーダーが捨てたフレーム(ビットレートに収まらないとき. 配信の始めからと直近 2 秒)
    pub dropped: u64,
    pub dropped_recent: u64,
}

/// サーバーから見た状態(読めたもの)
#[derive(Debug, Clone, Default, Serialize)]
pub struct ServerView {
    /// 状態を読む URL が分かっているか(RTMP は設定が要る)
    pub known: bool,
    pub status: Option<ServerStatus>,
    /// 状態を読む往復の時間(ミリ秒)
    pub rtt_ms: u64,
    /// 直前に読んでから増えた、欠けて届いたフレームの数
    pub gaps_recent: u64,
    /// 最後に読めなかった理由
    pub error: Option<String>,
}

impl ServerView {
    /// 読めた結果を入れる(欠けたフレームは前の値との差にする)
    pub fn update(&mut self, r: Result<(ServerStatus, u64), String>) {
        match r {
            Ok((s, rtt)) => {
                self.gaps_recent = self.status.as_ref().map(|p| s.stats.gaps.saturating_sub(p.stats.gaps)).unwrap_or(0);
                (self.status, self.rtt_ms, self.error) = (Some(s), rtt, None);
            }
            Err(e) => (self.status, self.gaps_recent, self.error) = (None, 0, Some(e)),
        }
    }

    /// 映像がサーバーに届くまでの遅れの目安(ミリ秒): 片道(往復の半分)+ 溜まっている分
    pub fn delay_ms(&self) -> Option<u64> {
        self.status.as_ref().filter(|s| s.live).map(|s| self.rtt_ms / 2 + s.stats.lag_ms)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Level {
    Ok,
    Info,
    Warn,
    Bad,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Issue {
    pub level: Level,
    pub text: String,
}

/// 判定に使うもの
pub struct Input<'a> {
    /// 送り先の状態(`live`・`connecting`・`closed`・エラーの文)
    pub state: &'a str,
    pub enc: &'a EncStats,
    /// 送る順番を待っているフレームの数(WHIP だけ)
    pub queue: Option<usize>,
    pub whip: Option<&'a WhipStats>,
    pub server: &'a ServerView,
}

fn issue(level: Level, text: impl Into<String>) -> Issue {
    Issue { level, text: text.into() }
}

/// 送る順番を待ってよいフレームの数(音声 50/秒 + 映像. これを超えると約 1 秒以上溜まっている)
const QUEUE_WARN: usize = 60;

/// 問題を重い順に返す(なければ「問題はありません」)
pub fn diagnose(i: &Input) -> Vec<Issue> {
    use Level::*;
    let mut v = vec![];
    match i.state {
        "live" => {}
        "connecting" => return vec![issue(Info, "送り先につないでいます")],
        "closed" => return vec![issue(Bad, "送り先との接続が終わりました")],
        "off" => return vec![issue(Info, "配信していません")],
        e => return vec![issue(Bad, format!("送り先につながっていません({})", e.trim_start_matches("エラー: ")))],
    }
    let e = i.enc;
    // アプリ側: 符号化
    let period_ms = 1000.0 / e.target_fps.max(1) as f64;
    let slow_fps = e.out_fps > 0.0 && e.out_fps < e.target_fps as f64 * 0.8;
    if slow_fps && e.encode_ms > period_ms * 0.8 {
        v.push(issue(Bad, format!("符号化が間に合わず、{:.0} fps に落ちています(PC の負荷が高い)", e.out_fps)));
    } else if slow_fps {
        v.push(issue(Warn, format!("送るフレームが {:.0} fps に減っています(目標 {} fps)", e.out_fps, e.target_fps)));
    }
    if e.dropped_recent > 0 {
        v.push(issue(Warn, "ビットレートに収まらず、エンコーダーがフレームを捨てています"));
    }
    // アプリ側: 送信
    if i.queue.is_some_and(|q| q > QUEUE_WARN) {
        v.push(issue(Bad, "送信が溜まっています(送り出しが追いついていません)"));
    }
    if let Some(w) = i.whip {
        if w.ice == "disconnected" {
            v.push(issue(Bad, "回線が途切れています(ICE が切れました)"));
        }
        match w.loss {
            Some(l) if l >= 0.05 => {
                v.push(issue(Bad, format!("上り回線でパケットが {:.0}% 失われています", l * 100.0)))
            }
            Some(l) if l >= 0.01 => {
                v.push(issue(Warn, format!("上り回線でパケットが {:.1}% 失われています", l * 100.0)))
            }
            _ => {}
        }
    }
    // サーバー側
    let srv = i.server;
    match (&srv.status, &srv.error) {
        (Some(s), _) if !s.live => v.push(issue(Warn, "サーバーにはまだ届いていません")),
        (Some(s), _) => {
            if s.media_idle_ms >= 2000 {
                v.push(issue(Bad, format!("サーバーに {:.0} 秒何も届いていません", s.media_idle_ms as f64 / 1000.0)));
            }
            match s.stats.lag_ms {
                l if l >= 1000 => {
                    v.push(issue(Bad, format!("上り回線が足りず、約 {:.1} 秒遅れて届いています", l as f64 / 1000.0)))
                }
                l if l >= 400 => {
                    v.push(issue(Warn, format!("届くのが {l} ms 遅れ始めています(上り回線が混んでいます)")))
                }
                _ => {}
            }
            if srv.gaps_recent > 0 || s.stats.loss_permille >= 20 {
                v.push(issue(Warn, "途中でパケットが失われ、映像が欠けて届いています"));
            }
            let sent = e.out_kbps;
            if sent >= 100.0 && (s.video.bitrate_kbps as f64) < sent * 0.7 {
                v.push(issue(
                    Warn,
                    format!("サーバーに届く量({} kbps)が送った量より少なくなっています", s.video.bitrate_kbps),
                ));
            }
            if e.out_fps >= 5.0 && s.video.fps > 0.0 && (s.video.fps as f64) < e.out_fps * 0.8 {
                v.push(issue(Warn, format!("サーバーに届くフレームが {:.0} fps に減っています", s.video.fps)));
            }
            if s.stats.keyframe_interval_ms > 5000 {
                v.push(issue(
                    Warn,
                    format!(
                        "キーフレームの間隔が {:.0} 秒と長く、途中から見る人の表示が遅れます",
                        s.stats.keyframe_interval_ms as f64 / 1000.0
                    ),
                ));
            }
            for r in &s.renditions {
                if let Some(t) = r.transcode.as_ref().filter(|t| t.active)
                    && (t.delay_ms >= 1000.0 || (s.video.fps > 0.0 && t.fps < s.video.fps * 0.7))
                {
                    v.push(issue(Warn, format!("サーバーの画質変換({})が追いついていません", r.id)));
                }
            }
        }
        (None, Some(err)) => v.push(issue(Info, format!("サーバーの状態を読めません({err})"))),
        (None, None) if !srv.known => {
            v.push(issue(Info, "サーバーの状態は読めません(RTMP は送り先の設定に「状態の URL」が要ります)"))
        }
        (None, None) => {}
    }
    if v.is_empty() {
        v.push(issue(Ok, "問題はありません"));
    }
    v.sort_by_key(|i| std::cmp::Reverse(i.level));
    v
}

/// 送り先 1 つの状態(UI に渡す)
#[derive(Debug, Clone, Serialize)]
pub struct OutputHealth {
    pub id: String,
    pub name: String,
    pub kind: String,
    pub state: String,
    /// 一番重い問題の色
    pub level: Level,
    pub issues: Vec<Issue>,
    pub enc: EncStats,
    pub queue: Option<usize>,
    pub whip: Option<WhipStats>,
    /// サイマルキャストのレイヤーの数(今は 1 つだけ送る)
    pub layers: u32,
    /// つなぎ直した回数(このアプリを起動してから)
    pub reconnects: u32,
    pub server: ServerView,
    /// 映像がサーバーに届くまでの遅れの目安(ミリ秒)
    pub delay_ms: Option<u64>,
}

/// [`OutputHealth`] の材料
pub struct Parts {
    pub id: String,
    pub name: String,
    pub kind: String,
    pub state: String,
    pub enc: EncStats,
    pub queue: Option<usize>,
    pub whip: Option<WhipStats>,
    pub reconnects: u32,
    pub server: ServerView,
}

impl OutputHealth {
    pub fn new(p: Parts) -> OutputHealth {
        let issues =
            diagnose(&Input { state: &p.state, enc: &p.enc, queue: p.queue, whip: p.whip.as_ref(), server: &p.server });
        OutputHealth {
            level: level(&issues),
            delay_ms: p.server.delay_ms(),
            issues,
            id: p.id,
            name: p.name,
            kind: p.kind,
            state: p.state,
            enc: p.enc,
            queue: p.queue,
            whip: p.whip,
            layers: 1,
            reconnects: p.reconnects,
            server: p.server,
        }
    }
}

/// 一番重いもの
pub fn level(issues: &[Issue]) -> Level {
    issues.iter().map(|i| i.level).max().unwrap_or(Level::Ok)
}

#[cfg(test)]
mod tests {
    use super::*;
    use tsumami_broadcast::status::{Rendition, Transcode};

    fn enc() -> EncStats {
        EncStats {
            target_kbps: 3000,
            target_fps: 30,
            out_kbps: 2900.0,
            out_fps: 30.0,
            encode_ms: 8.0,
            encode_max_ms: 12.0,
            ..Default::default()
        }
    }

    fn server() -> ServerView {
        let mut s = ServerStatus { live: true, ..Default::default() };
        (s.video.bitrate_kbps, s.video.fps, s.stats.keyframe_interval_ms) = (2850, 30.0, 2000);
        ServerView { known: true, status: Some(s), rtt_ms: 40, ..Default::default() }
    }

    fn texts(e: &EncStats, q: Option<usize>, w: Option<&WhipStats>, s: &ServerView) -> Vec<Issue> {
        diagnose(&Input { state: "live", enc: e, queue: q, whip: w, server: s })
    }

    fn has(v: &[Issue], level: Level, part: &str) -> bool {
        v.iter().any(|i| i.level == level && i.text.contains(part))
    }

    #[test]
    fn 問題なし() {
        let w = WhipStats { ice: "connected".into(), loss: Some(0.0), ..Default::default() };
        let v = texts(&enc(), Some(3), Some(&w), &server());
        assert_eq!(v, vec![issue(Level::Ok, "問題はありません")]);
        assert_eq!(server().delay_ms(), Some(20));
    }

    #[test]
    fn 送り先の状態() {
        let s = ServerView::default();
        let d = |st| diagnose(&Input { state: st, enc: &enc(), queue: None, whip: None, server: &s });
        assert_eq!(level(&d("connecting")), Level::Info);
        assert!(has(&d("エラー: 403"), Level::Bad, "つながっていません(403)"));
        assert_eq!(level(&d("closed")), Level::Bad);
    }

    #[test]
    fn 符号化が間に合わない() {
        let e = EncStats { out_fps: 18.0, encode_ms: 40.0, ..enc() };
        let v = texts(&e, None, None, &server());
        assert!(has(&v, Level::Bad, "符号化が間に合わず"), "{v:?}");
        // 符号化は速いがフレームが減っている
        let e = EncStats { out_fps: 18.0, ..enc() };
        assert!(has(&texts(&e, None, None, &server()), Level::Warn, "18 fps に減って"));
        let e = EncStats { dropped_recent: 4, ..enc() };
        assert!(has(&texts(&e, None, None, &server()), Level::Warn, "フレームを捨てています"));
    }

    #[test]
    fn 上り回線() {
        let w = WhipStats { ice: "connected".into(), loss: Some(0.08), ..Default::default() };
        let mut s = server();
        let st = s.status.as_mut().unwrap();
        (st.stats.lag_ms, st.video.bitrate_kbps) = (1500, 1200);
        s.gaps_recent = 2;
        let v = texts(&enc(), Some(200), Some(&w), &s);
        for part in ["8% 失われて", "約 1.5 秒遅れて", "送信が溜まって"] {
            assert!(has(&v, Level::Bad, part), "{part}: {v:?}");
        }
        assert!(has(&v, Level::Warn, "欠けて届いて") && has(&v, Level::Warn, "1200 kbps"));
        // 重い順
        assert_eq!(v[0].level, Level::Bad);
        assert_eq!(v.last().unwrap().level, Level::Warn);
        let w = WhipStats { ice: "disconnected".into(), ..Default::default() };
        assert!(has(&texts(&enc(), None, Some(&w), &server()), Level::Bad, "途切れて"));
    }

    #[test]
    fn サーバー側() {
        let mut s = server();
        let st = s.status.as_mut().unwrap();
        (st.media_idle_ms, st.stats.keyframe_interval_ms, st.video.fps) = (3000, 8000, 12.0);
        st.renditions = vec![Rendition {
            id: "480p".into(),
            transcode: Some(Transcode { active: true, fps: 10.0, delay_ms: 1500.0, ..Default::default() }),
            ..Default::default()
        }];
        let v = texts(&enc(), None, None, &s);
        assert!(has(&v, Level::Bad, "3 秒何も届いていません"));
        for part in ["キーフレームの間隔が 8 秒", "12 fps に減って", "画質変換(480p)"] {
            assert!(has(&v, Level::Warn, part), "{part}: {v:?}");
        }
        // まだ届いていない・読めない・URL が分からない
        let s = ServerView {
            known: true,
            status: Some(ServerStatus { live: false, ..Default::default() }),
            ..Default::default()
        };
        assert!(has(&texts(&enc(), None, None, &s), Level::Warn, "まだ届いていません"));
        assert_eq!(s.delay_ms(), None);
        let s = ServerView { known: true, error: Some("404".into()), ..Default::default() };
        assert!(has(&texts(&enc(), None, None, &s), Level::Info, "読めません(404)"));
        let s = ServerView::default();
        assert!(has(&texts(&enc(), None, None, &s), Level::Info, "状態の URL"));
    }

    #[test]
    fn 欠けたフレームは差で数える() {
        let mut v = ServerView { known: true, ..Default::default() };
        let with_gaps = |g| {
            let mut s = ServerStatus { live: true, ..Default::default() };
            s.stats.gaps = g;
            Ok((s, 30))
        };
        v.update(with_gaps(5));
        assert_eq!(v.gaps_recent, 0);
        v.update(with_gaps(8));
        assert_eq!((v.gaps_recent, v.rtt_ms), (3, 30));
        v.update(Err("切れた".into()));
        assert!(v.status.is_none() && v.error.is_some());
    }
}
