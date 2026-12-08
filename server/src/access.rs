//! 配信・視聴の許可. 受け取り(WHIP・RTMP)と視聴(WHEP・LL-HLS・視聴ページ)はここに問い合わせる.
//!
//! | | 決め方(上から順に) |
//! |---|---|
//! | 配信 | `[[streams]]` にある名前ならキーが一致すれば許可、違えば拒否 → ゲストの接頭辞(`[guest]`)の名前なら、取り消されていない配信用トークンで許可(期限は始めるときだけ確かめる)、違えば拒否 → Webhook があれば `publish` を問い合わせる → 拒否 |
//! | 視聴 | 視聴トークンがあれば、正しく取り消されていなければ許可(期限はトークンの期限)、違えば拒否 → Webhook があれば `play` を問い合わせる → `require_token` なら拒否、でなければ許可 |

use std::collections::HashMap;
use std::net::{IpAddr, SocketAddr};
use std::time::{Duration, Instant, SystemTime};

use parking_lot::Mutex;

use crate::config::Config;
use crate::config::GuestConfig;
use crate::token::{Claims, PUBLISH, Revocations, TokenError, ViewerTokens};
use crate::webhook::{Event, EventKind, Webhook};

/// 許可の結果
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Grant {
    /// 許可. `until` を過ぎたら切る(なければ切らない). `token` は視聴トークンで許可したときの中身(取り消しに使う)
    Allowed {
        until: Option<SystemTime>,
        token: Option<Claims>,
    },
    Denied(String),
}

impl Grant {
    pub fn is_allowed(&self) -> bool {
        matches!(self, Grant::Allowed { .. })
    }
}

/// 配信・視聴の要求
#[derive(Debug, Clone, Default)]
pub struct Request {
    pub stream: String,
    /// `whip`・`rtmp`・`whep`・`hls`
    pub protocol: &'static str,
    pub remote: Option<SocketAddr>,
    /// 配信: ストリームキー. 視聴: 視聴トークン
    pub secret: Option<String>,
    /// 視聴: セッションの ID(Webhook に渡す)
    pub session: Option<String>,
}

pub struct Access {
    keys: HashMap<String, String>,
    pub webhook: Option<Webhook>,
    pub tokens: Option<ViewerTokens>,
    /// 視聴の取り消し(API の `DELETE /streams/{name}/viewers`)
    pub revocations: Revocations,
    /// ゲストの配信用トークンの取り消し(発行し直したときと API の `DELETE /streams/{name}/publish-tokens`)
    pub publish_revocations: Revocations,
    /// 鍵・トークンの誤りの数(総当たりを抑える)
    pub failures: Failures,
    guest: GuestConfig,
    require_token: bool,
}

impl Access {
    pub fn new(cfg: &Config) -> Access {
        Access {
            keys: cfg.streams.iter().map(|s| (s.name.clone(), s.key.clone())).collect(),
            webhook: Webhook::new(&cfg.webhook),
            tokens: (!cfg.viewer.token_secret.is_empty()).then(|| ViewerTokens::new(&cfg.viewer.token_secret)),
            revocations: Revocations::default(),
            publish_revocations: Revocations::default(),
            failures: Failures::default(),
            guest: cfg.guest.clone(),
            require_token: cfg.viewer.require_token,
        }
    }

    fn event(kind: EventKind, r: &Request) -> Event {
        let mut ev = Event::new(kind, &r.stream);
        ev.protocol = Some(r.protocol.to_string());
        ev.remote_addr = r.remote.map(|a| a.to_string());
        ev.session = r.session.clone();
        // ストリームキーは配信の問い合わせ(publish)にだけ載せる(publish_done には載せない)
        match kind {
            EventKind::Publish => ev.key = r.secret.clone(),
            EventKind::Play | EventKind::PlayDone => ev.token = r.secret.clone(),
            EventKind::PublishDone | EventKind::RecordingDone => {}
        }
        ev
    }

    async fn ask(&self, w: &Webhook, kind: EventKind, r: &Request) -> Grant {
        let d = w.ask(&Self::event(kind, r)).await;
        if d.allow {
            Grant::Allowed { until: d.expires_in_sec.map(|s| SystemTime::now() + Duration::from_secs(s)), token: None }
        } else {
            Grant::Denied(d.reason.unwrap_or_else(|| "許可されませんでした".into()))
        }
    }

    /// 配信してよいか
    pub async fn authorize_publish(&self, r: &Request) -> Grant {
        if let Some(k) = self.keys.get(&r.stream) {
            let ok = r.secret.as_deref().is_some_and(|s| tsumami_turn::proto::ct_eq(s.as_bytes(), k.as_bytes()));
            return if ok {
                Grant::Allowed { until: None, token: None }
            } else {
                Grant::Denied("ストリームキーが違います".into())
            };
        }
        if self.guest.is_guest(&r.stream) {
            return self.authorize_guest(r);
        }
        match &self.webhook {
            Some(w) => self.ask(w, EventKind::Publish, r).await,
            None => Grant::Denied("登録されていないストリームです".into()),
        }
    }

    /// このストリームの鍵の誤りを数える単位
    pub fn target(&self, stream: &str) -> Target {
        match self.keys.contains_key(stream) {
            true => Target::Stream(stream.to_string()),
            false => Target::Other,
        }
    }

    /// `[[streams]]` のキーと一致するか(登録されていないストリームは None). Webhook には問い合わせない
    pub fn static_key_matches(&self, stream: &str, key: &str) -> Option<bool> {
        self.keys.get(stream).map(|k| tsumami_turn::proto::ct_eq(k.as_bytes(), key.as_bytes()))
    }

    /// ゲストの配信: 配信用トークン(取り消されていないもの)だけで許可する. 期限は始めるときだけ確かめ、つながった配信は期限で切らない
    fn authorize_guest(&self, r: &Request) -> Grant {
        let (Some(t), Some(tokens)) = (r.secret.as_deref().filter(|t| !t.is_empty()), &self.tokens) else {
            return Grant::Denied("ゲストの配信には配信用トークンが必要です".into());
        };
        match tokens.verify_kind(t, &r.stream, Some(PUBLISH)) {
            Ok(c) if self.publish_revocations.is_revoked(&c) => Grant::Denied(TokenError::Revoked.to_string()),
            Ok(c) => Grant::Allowed { until: None, token: Some(c) },
            Err(e) => Grant::Denied(e.to_string()),
        }
    }

    /// キーそのものから `[[streams]]` のストリーム名を探す(RTMP で `?key=` を付けずにキーだけを送ってきたとき)
    pub fn stream_for_key(&self, key: &str) -> Option<String> {
        self.keys.iter().find(|(_, k)| tsumami_turn::proto::ct_eq(k.as_bytes(), key.as_bytes())).map(|(n, _)| n.clone())
    }

    /// 視聴してよいか
    pub async fn authorize_play(&self, r: &Request) -> Grant {
        if let (Some(t), Some(tokens)) = (r.secret.as_deref().filter(|t| !t.is_empty()), &self.tokens) {
            return match tokens.verify(t, &r.stream) {
                Ok(c) if self.revocations.is_revoked(&c) => Grant::Denied(TokenError::Revoked.to_string()),
                Ok(c) => {
                    Grant::Allowed { until: Some(SystemTime::UNIX_EPOCH + Duration::from_secs(c.exp)), token: Some(c) }
                }
                Err(e) => Grant::Denied(e.to_string()),
            };
        }
        match &self.webhook {
            Some(w) => self.ask(w, EventKind::Play, r).await,
            None if self.require_token => Grant::Denied("視聴トークンが必要です".into()),
            None => Grant::Allowed { until: None, token: None },
        }
    }

    /// 許可した後に取り消されたか(視聴トークンで許可したものだけ. 許可と取り消しが重なったときと、LL-HLS の許可の覚えに使う)
    pub fn revoked(&self, token: Option<&Claims>) -> bool {
        token.is_some_and(|c| self.revocations.is_revoked(c))
    }

    /// 終わったことを Webhook に知らせる(`publish_done`・`play_done`)
    pub fn notify_done(&self, kind: EventKind, r: &Request) {
        if let Some(w) = &self.webhook {
            w.notify(Self::event(kind, r));
        }
    }
}

/// 鍵の誤りを数える単位(同じ NAT の後ろの人の誤りで、ほかの鍵を使う人まで断らないように分ける)
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum Target {
    /// 管理トークン
    Admin,
    /// `[[streams]]` のストリーム(そのストリームキー)
    Stream(String),
    /// それ以外(ゲストの配信用トークン・Webhook に任せる名前・RTMP のキーだけの名前). 名前ごとに分けると覚える数が増えるのでまとめる
    Other,
}

/// 鍵の総当たりを抑える: 相手の IP(IPv6 は /64)と [`Target`] ごとに、ストリームキー・配信用トークン・管理トークンの誤りを数え、
/// [`Failures::WINDOW`] の間に [`Failures::LIMIT`] 回を超えたら、その区切りが終わるまで確かめずに断る(429).
/// 正しい鍵は数えない. 覚える数には上限がある(あふれたら、いちばん古いものを消す)
#[derive(Default)]
pub struct Failures {
    map: Mutex<HashMap<(IpAddr, Target), (Instant, u32)>>,
}

impl Failures {
    pub const WINDOW: Duration = Duration::from_secs(60);
    pub const LIMIT: u32 = 20;
    const MAX_ENTRIES: usize = 10_000;

    /// 相手を数える単位(IPv6 は /64)
    pub(crate) fn key(ip: IpAddr) -> IpAddr {
        match ip.to_canonical() {
            IpAddr::V6(v6) => IpAddr::V6((u128::from(v6) & !((1u128 << 64) - 1)).into()),
            v4 => v4,
        }
    }

    /// 断る(数え過ぎた)か. 相手が分からなければ断らない
    pub fn blocked(&self, ip: Option<IpAddr>, target: &Target) -> bool {
        self.blocked_at(ip, target, Instant::now())
    }

    fn blocked_at(&self, ip: Option<IpAddr>, target: &Target, now: Instant) -> bool {
        let Some(ip) = ip else { return false };
        self.map
            .lock()
            .get(&(Self::key(ip), target.clone()))
            .is_some_and(|&(start, n)| n >= Self::LIMIT && now.duration_since(start) < Self::WINDOW)
    }

    /// 誤りを 1 回数える
    pub fn fail(&self, ip: Option<IpAddr>, target: Target) {
        self.fail_at(ip, target, Instant::now())
    }

    fn fail_at(&self, ip: Option<IpAddr>, target: Target, now: Instant) {
        let Some(ip) = ip else { return };
        let mut g = self.map.lock();
        let k = (Self::key(ip), target);
        if g.len() >= Self::MAX_ENTRIES && !g.contains_key(&k) {
            g.retain(|_, (start, _)| now.duration_since(*start) < Self::WINDOW);
            // 区切りの中のものでいっぱいなら、いちばん古いものを消す(数えるのをやめると総当たりを抑えられない)
            if g.len() >= Self::MAX_ENTRIES
                && let Some(old) = g.iter().min_by_key(|(_, (start, _))| *start).map(|(k, _)| k.clone())
            {
                g.remove(&old);
            }
        }
        let e = g.entry(k).or_insert((now, 0));
        if now.duration_since(e.0) >= Self::WINDOW {
            *e = (now, 0);
        }
        e.1 = e.1.saturating_add(1);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn access(extra: &str) -> Access {
        let cfg = Config::parse(&format!("{extra}\n[[streams]]\nname = \"main\"\nkey = \"k1\"\n"), &[]).unwrap();
        Access::new(&cfg)
    }

    fn req(stream: &str, secret: Option<&str>) -> Request {
        Request { stream: stream.into(), protocol: "whip", secret: secret.map(Into::into), ..Default::default() }
    }

    #[test]
    fn stream_key_only_in_publish() {
        let r = req("main", Some("secret-key"));
        assert_eq!(Access::event(EventKind::Publish, &r).key.as_deref(), Some("secret-key"));
        let done = Access::event(EventKind::PublishDone, &r);
        assert!(done.key.is_none() && done.token.is_none());
        assert_eq!(Access::event(EventKind::Play, &r).token.as_deref(), Some("secret-key"));
    }

    #[tokio::test]
    async fn publish_by_static_key() {
        let a = access("");
        assert!(a.authorize_publish(&req("main", Some("k1"))).await.is_allowed());
        assert!(!a.authorize_publish(&req("main", Some("k2"))).await.is_allowed());
        assert!(!a.authorize_publish(&req("main", None)).await.is_allowed());
        assert!(!a.authorize_publish(&req("other", Some("k1"))).await.is_allowed());
        assert_eq!(a.stream_for_key("k1").as_deref(), Some("main"));
        assert_eq!(a.stream_for_key("k2"), None);
        assert_eq!((a.static_key_matches("main", "k1"), a.static_key_matches("main", "x")), (Some(true), Some(false)));
        assert_eq!(a.static_key_matches("other", "k1"), None);
    }

    #[tokio::test]
    async fn guest_publish() {
        let a = access("[viewer]\ntoken_secret = \"v\"\n[guest]\nenabled = true");
        let tokens = a.tokens.as_ref().unwrap();
        let ttl = Duration::from_secs(60);
        let (t, c) = tokens.issue_kind("guest-a", ttl, None, Some(PUBLISH), SystemTime::now());
        assert_eq!(
            a.authorize_publish(&req("guest-a", Some(&t))).await,
            Grant::Allowed { until: None, token: Some(c) }
        );
        // 別のストリーム・トークンなし・視聴トークン
        assert!(!a.authorize_publish(&req("guest-b", Some(&t))).await.is_allowed());
        assert!(!a.authorize_publish(&req("guest-a", None)).await.is_allowed());
        let (v, _) = tokens.issue("guest-a", ttl, None);
        assert!(!a.authorize_publish(&req("guest-a", Some(&v))).await.is_allowed());
        // 配信用トークンで視聴はできない
        assert!(!a.authorize_play(&req("guest-a", Some(&t))).await.is_allowed());
        // 接頭辞の外では使えない(Webhook もないので断る)
        let (m, _) = tokens.issue_kind("main", ttl, None, Some(PUBLISH), SystemTime::now());
        assert!(!a.authorize_publish(&req("main", Some(&m))).await.is_allowed());
        // 取り消し
        a.publish_revocations.revoke("guest-a", None);
        assert_eq!(
            a.authorize_publish(&req("guest-a", Some(&t))).await,
            Grant::Denied(TokenError::Revoked.to_string())
        );
    }

    #[test]
    fn failures_limit_per_ip() {
        let f = Failures::default();
        let t0 = Instant::now();
        let main = Target::Stream("main".into());
        let a: IpAddr = "192.0.2.1".parse().unwrap();
        let b: IpAddr = "192.0.2.2".parse().unwrap();
        for _ in 0..Failures::LIMIT {
            assert!(!f.blocked_at(Some(a), &main, t0));
            f.fail_at(Some(a), main.clone(), t0);
        }
        assert!(f.blocked_at(Some(a), &main, t0) && !f.blocked_at(Some(b), &main, t0), "IP ごと");
        assert!(!f.blocked_at(None, &main, t0), "相手が分からなければ断らない");
        // 同じ IP(NAT の後ろ)でも、ほかのストリーム・管理トークンは断らない
        let cam = Target::Stream("cam".into());
        assert!(!f.blocked_at(Some(a), &cam, t0) && !f.blocked_at(Some(a), &Target::Admin, t0));
        assert!(!f.blocked_at(Some(a), &Target::Other, t0));
        // 区切りが終われば数え直す
        let later = t0 + Failures::WINDOW;
        assert!(!f.blocked_at(Some(a), &main, later));
        f.fail_at(Some(a), main.clone(), later);
        assert!(!f.blocked_at(Some(a), &main, later));
        // IPv6 は /64 ごと
        let v6 = |s: &str| Some(s.parse::<IpAddr>().unwrap());
        for i in 0..Failures::LIMIT {
            f.fail_at(v6(&format!("2001:db8::{i:x}")), Target::Admin, t0);
        }
        assert!(f.blocked_at(v6("2001:db8::ffff"), &Target::Admin, t0));
        assert!(!f.blocked_at(v6("2001:db8:0:1::1"), &Target::Admin, t0));
    }

    #[test]
    fn failures_full_table() {
        let f = Failures::default();
        let t0 = Instant::now();
        for i in 0..Failures::MAX_ENTRIES as u32 {
            f.fail_at(Some(IpAddr::from(i.to_be_bytes())), Target::Other, t0);
        }
        // いっぱいでも数える(いちばん古いものを消す)
        let a: IpAddr = "203.0.113.9".parse().unwrap();
        let t1 = t0 + Duration::from_secs(1);
        for _ in 0..Failures::LIMIT {
            f.fail_at(Some(a), Target::Admin, t1);
        }
        assert!(f.blocked_at(Some(a), &Target::Admin, t1));
        assert_eq!(f.map.lock().len(), Failures::MAX_ENTRIES);
    }

    #[test]
    fn failure_targets() {
        let a = access("[viewer]\ntoken_secret = \"v\"\n[guest]\nenabled = true");
        assert_eq!(a.target("main"), Target::Stream("main".into()));
        // 登録していない名前はまとめる(名前を変えて覚える数を増やさせない)
        assert_eq!(a.target("guest-a"), Target::Other);
        assert_eq!(a.target("anything"), Target::Other);
    }

    #[tokio::test]
    async fn play_with_tokens() {
        let open = access("");
        assert!(open.authorize_play(&req("main", None)).await.is_allowed());
        let a = access("[viewer]\ntoken_secret = \"v\"\nrequire_token = true");
        assert!(!a.authorize_play(&req("main", None)).await.is_allowed());
        let (t, c) = a.tokens.as_ref().unwrap().issue("main", Duration::from_secs(60), None);
        let g = a.authorize_play(&req("main", Some(&t))).await;
        assert_eq!(
            g,
            Grant::Allowed { until: Some(SystemTime::UNIX_EPOCH + Duration::from_secs(c.exp)), token: Some(c) }
        );
        assert!(!a.authorize_play(&req("other", Some(&t))).await.is_allowed());
        assert!(!a.authorize_play(&req("main", Some("bad.token"))).await.is_allowed());
        // 取り消した後は使えない. 後で発行したものは使える
        a.revocations.revoke("main", None);
        assert_eq!(a.authorize_play(&req("main", Some(&t))).await, Grant::Denied(TokenError::Revoked.to_string()));
        std::thread::sleep(Duration::from_millis(2));
        let (t2, _) = a.tokens.as_ref().unwrap().issue("main", Duration::from_secs(60), None);
        assert!(a.authorize_play(&req("main", Some(&t2))).await.is_allowed());
    }
}
