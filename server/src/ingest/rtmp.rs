//! RTMP の受け取り(純 Rust). OBS・FFmpeg・アプリの配信機能(FFmpeg)から受ける.
//!
//! - ハンドシェイクは単純なもの(S2 は C1 をそのまま返す. 暗号化の RTMPE は使えない)
//! - チャンク([`ChunkReader`]・[`ChunkWriter`])と AMF0([`Amf`])のコマンド: `connect`・`releaseStream`・`FCPublish`・
//!   `createStream`・`publish`・`deleteStream`・`FCUnpublish`
//! - ストリーム名とキー: `publish` の名前が `{stream}?key=<キー>` ならその 2 つ. `?key=` がなければ名前そのものをキーとして
//!   `[[streams]]` から探し、なければ名前をストリーム名にする(Webhook に任せる)
//! - FLV の映像は H.264(AVC)だけ. AVCC を Annex B に直し、sequence header の SPS・PPS をキーフレームの前に付ける
//! - FLV の音声は AAC だけ. aac の Track にそのまま流し、[`super::aac`] で Opus にしたものを opus の Track に流す
//! - 時刻は FLV のミリ秒(映像と音声で共通)を、最初のメッセージを 0 としてマイクロ秒に直す. 映像は CTS を足して pts にする

use std::collections::HashMap;
use std::net::{IpAddr, SocketAddr};
use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use bytes::Bytes;
use parking_lot::Mutex;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, BufReader};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::Semaphore;

use super::aac::{AacConfig, AacToOpus};
use super::h264::{self, AvcConfig};
use super::{AudioIn, Live, MEDIA_TIMEOUT, Reject, VideoIn};
use crate::Ctx;
use crate::access::{Failures, Target};
use crate::streams::{AudioCodec, Ingest, TrackInfo};

/// ハンドシェイクの C1・S1 などの長さ
pub const HANDSHAKE_SIZE: usize = 1536;
/// 何も届かなければ切る時間
const READ_TIMEOUT: Duration = Duration::from_secs(30);
/// 1 つのメッセージの長さの上限
const MAX_MESSAGE: usize = 16 * 1024 * 1024;
/// 配信を許可するまで(connect 〜 publish)のメッセージの長さの上限. 認証の前に大きなものを溜めさせない
const MAX_MESSAGE_BEFORE_PUBLISH: usize = 64 * 1024;
/// コマンド(AMF)の長さの上限. 小さな値を並べた大きなものは、読むとメモリが何倍にもなるので読まない
const MAX_COMMAND: usize = 64 * 1024;
/// チャンクストリームの数の上限(ふつうは数本. 途中のメッセージを溜める場所なので、増やして溜めさせない)
const MAX_CHUNK_STREAMS: usize = 64;
/// 接続してから配信を始める(publish)までの時間の上限
const PUBLISH_TIMEOUT: Duration = Duration::from_secs(30);
/// こちらから送るチャンクの大きさ
const OUT_CHUNK: usize = 4096;
const WINDOW: u32 = 2_500_000;
/// 同時の接続の数の上限(全体). 認証の前の接続でタスクとメモリを使い切らせない
const MAX_CONNECTIONS: usize = 256;
/// 同時の接続の数の上限(相手の IP ごと. IPv6 は /64 ごと)
const MAX_CONNECTIONS_PER_IP: usize = 8;

pub const MSG_SET_CHUNK_SIZE: u8 = 1;
pub const MSG_ABORT: u8 = 2;
pub const MSG_ACK: u8 = 3;
pub const MSG_USER_CONTROL: u8 = 4;
pub const MSG_WINDOW_ACK: u8 = 5;
pub const MSG_PEER_BANDWIDTH: u8 = 6;
pub const MSG_AUDIO: u8 = 8;
pub const MSG_VIDEO: u8 = 9;
pub const MSG_DATA_AMF3: u8 = 15;
pub const MSG_COMMAND_AMF3: u8 = 17;
pub const MSG_DATA_AMF0: u8 = 18;
pub const MSG_COMMAND_AMF0: u8 = 20;

// ---------------------------------------------------------------- AMF0

/// AMF0 の値
#[derive(Debug, Clone, PartialEq)]
pub enum Amf {
    Number(f64),
    Bool(bool),
    String(String),
    /// Object と ECMA Array
    Object(Vec<(String, Amf)>),
    Null,
    Undefined,
    Array(Vec<Amf>),
}

impl Amf {
    pub fn str(&self) -> Option<&str> {
        match self {
            Amf::String(s) => Some(s),
            _ => None,
        }
    }

    pub fn num(&self) -> Option<f64> {
        match self {
            Amf::Number(n) => Some(*n),
            _ => None,
        }
    }

    pub fn get(&self, key: &str) -> Option<&Amf> {
        match self {
            Amf::Object(v) => v.iter().find(|(k, _)| k == key).map(|(_, v)| v),
            _ => None,
        }
    }

    pub fn object(v: &[(&str, Amf)]) -> Amf {
        Amf::Object(v.iter().map(|(k, v)| (k.to_string(), v.clone())).collect())
    }

    pub fn encode(&self, out: &mut Vec<u8>) {
        fn key(out: &mut Vec<u8>, s: &str) {
            out.extend_from_slice(&(s.len() as u16).to_be_bytes());
            out.extend_from_slice(s.as_bytes());
        }
        match self {
            Amf::Number(n) => {
                out.push(0);
                out.extend_from_slice(&n.to_be_bytes());
            }
            Amf::Bool(b) => out.extend_from_slice(&[1, *b as u8]),
            Amf::String(s) if s.len() > 0xffff => {
                out.push(12);
                out.extend_from_slice(&(s.len() as u32).to_be_bytes());
                out.extend_from_slice(s.as_bytes());
            }
            Amf::String(s) => {
                out.push(2);
                key(out, s);
            }
            Amf::Object(v) => {
                out.push(3);
                for (k, v) in v {
                    key(out, k);
                    v.encode(out);
                }
                out.extend_from_slice(&[0, 0, 9]);
            }
            Amf::Null => out.push(5),
            Amf::Undefined => out.push(6),
            Amf::Array(v) => {
                out.push(10);
                out.extend_from_slice(&(v.len() as u32).to_be_bytes());
                for x in v {
                    x.encode(out);
                }
            }
        }
    }

    /// 値を並べたもの(コマンドの本文)を読む
    pub fn decode_all(mut b: &[u8]) -> Result<Vec<Amf>> {
        let mut v = vec![];
        while !b.is_empty() {
            v.push(Amf::decode(&mut b, 0)?);
        }
        Ok(v)
    }

    fn decode(b: &mut &[u8], depth: usize) -> Result<Amf> {
        if depth > 32 {
            bail!("AMF0 の入れ子が深すぎます");
        }
        fn take<'a>(b: &mut &'a [u8], n: usize) -> Result<&'a [u8]> {
            if b.len() < n {
                bail!("AMF0 が途中で切れています");
            }
            let (h, t) = b.split_at(n);
            *b = t;
            Ok(h)
        }
        fn utf8(b: &mut &[u8], n: usize) -> Result<String> {
            Ok(String::from_utf8_lossy(take(b, n)?).into_owned())
        }
        fn u16_(b: &mut &[u8]) -> Result<usize> {
            Ok(u16::from_be_bytes(take(b, 2)?.try_into()?) as usize)
        }
        fn u32_(b: &mut &[u8]) -> Result<usize> {
            Ok(u32::from_be_bytes(take(b, 4)?.try_into()?) as usize)
        }
        fn props(b: &mut &[u8], depth: usize) -> Result<Vec<(String, Amf)>> {
            let mut v = vec![];
            loop {
                let n = u16_(b)?;
                let k = utf8(b, n)?;
                if n == 0 && b.first() == Some(&9) {
                    take(b, 1)?;
                    return Ok(v);
                }
                v.push((k, Amf::decode(b, depth + 1)?));
            }
        }
        let t = take(b, 1)?[0];
        Ok(match t {
            0 => Amf::Number(f64::from_be_bytes(take(b, 8)?.try_into()?)),
            1 => Amf::Bool(take(b, 1)?[0] != 0),
            2 => {
                let n = u16_(b)?;
                Amf::String(utf8(b, n)?)
            }
            3 => Amf::Object(props(b, depth)?),
            5 => Amf::Null,
            6 => Amf::Undefined,
            8 => {
                u32_(b)?;
                Amf::Object(props(b, depth)?)
            }
            10 => {
                let n = u32_(b)?;
                let mut v = Vec::with_capacity(n.min(1024));
                for _ in 0..n {
                    v.push(Amf::decode(b, depth + 1)?);
                }
                Amf::Array(v)
            }
            11 => {
                let ms = f64::from_be_bytes(take(b, 8)?.try_into()?);
                take(b, 2)?;
                Amf::Number(ms)
            }
            12 => {
                let n = u32_(b)?;
                Amf::String(utf8(b, n)?)
            }
            _ => bail!("AMF0 の型 {t} は読めません"),
        })
    }
}

/// コマンドの本文を作る
pub fn command(values: &[Amf]) -> Vec<u8> {
    let mut out = vec![];
    for v in values {
        v.encode(&mut out);
    }
    out
}

// ---------------------------------------------------------------- チャンク

/// RTMP のメッセージ
#[derive(Debug, Clone, PartialEq)]
pub struct Message {
    pub csid: u32,
    /// ミリ秒
    pub timestamp: u32,
    pub type_id: u8,
    pub stream_id: u32,
    pub payload: Vec<u8>,
}

#[derive(Default)]
struct ChunkState {
    timestamp: u32,
    /// 前のヘッダーの時刻の欄(fmt 0 なら絶対値、1・2 なら差. FFmpeg と同じ扱い)
    ts_field: u32,
    length: usize,
    type_id: u8,
    stream_id: u32,
    ext: bool,
    buf: Vec<u8>,
}

/// チャンクを読んでメッセージにまとめる
pub struct ChunkReader {
    chunk_size: usize,
    /// メッセージの長さの上限
    pub max_message: usize,
    states: HashMap<u32, ChunkState>,
    /// 読んだバイト数(Acknowledgement 用)
    pub bytes_read: u64,
}

impl Default for ChunkReader {
    fn default() -> Self {
        ChunkReader { chunk_size: 128, max_message: MAX_MESSAGE, states: HashMap::new(), bytes_read: 0 }
    }
}

impl ChunkReader {
    async fn bytes<R: AsyncRead + Unpin, const N: usize>(&mut self, r: &mut R) -> Result<[u8; N]> {
        let mut b = [0u8; N];
        r.read_exact(&mut b).await?;
        self.bytes_read += N as u64;
        Ok(b)
    }

    /// メッセージ 1 つ. Set Chunk Size と Abort はここで処理する(メッセージは返す)
    pub async fn read<R: AsyncRead + Unpin>(&mut self, r: &mut R) -> Result<Message> {
        loop {
            let [b0] = self.bytes::<R, 1>(r).await?;
            let fmt = b0 >> 6;
            let csid = match b0 & 0x3f {
                0 => 64 + self.bytes::<R, 1>(r).await?[0] as u32,
                1 => {
                    let b = self.bytes::<R, 2>(r).await?;
                    64 + b[0] as u32 + b[1] as u32 * 256
                }
                c => c as u32,
            };
            if !self.states.contains_key(&csid) && self.states.len() >= MAX_CHUNK_STREAMS {
                bail!("RTMP のチャンクストリームが多すぎます");
            }
            let mut st = self.states.remove(&csid).unwrap_or_default();
            let u24 = |b: &[u8]| (b[0] as u32) << 16 | (b[1] as u32) << 8 | b[2] as u32;
            let new_message = st.buf.is_empty();
            match fmt {
                0 => {
                    let h = self.bytes::<R, 11>(r).await?;
                    (st.length, st.type_id) = (u24(&h[3..6]) as usize, h[6]);
                    st.stream_id = u32::from_le_bytes(h[7..11].try_into().unwrap());
                    let mut ts = u24(&h[0..3]);
                    st.ext = ts == 0xff_ffff;
                    if st.ext {
                        ts = u32::from_be_bytes(self.bytes::<R, 4>(r).await?);
                    }
                    (st.timestamp, st.ts_field) = (ts, ts);
                    st.buf.clear();
                }
                1 | 2 => {
                    let mut delta;
                    if fmt == 1 {
                        let h = self.bytes::<R, 7>(r).await?;
                        delta = u24(&h[0..3]);
                        (st.length, st.type_id) = (u24(&h[3..6]) as usize, h[6]);
                    } else {
                        delta = u24(&self.bytes::<R, 3>(r).await?);
                    }
                    st.ext = delta == 0xff_ffff;
                    if st.ext {
                        delta = u32::from_be_bytes(self.bytes::<R, 4>(r).await?);
                    }
                    st.ts_field = delta;
                    st.timestamp = st.timestamp.wrapping_add(delta);
                    st.buf.clear();
                }
                _ => {
                    if st.ext {
                        self.bytes::<R, 4>(r).await?;
                    }
                    if new_message {
                        st.timestamp = st.timestamp.wrapping_add(st.ts_field);
                    }
                }
            }
            if st.length > self.max_message {
                bail!("RTMP のメッセージが大きすぎます({} バイト)", st.length);
            }
            let n = self.chunk_size.min(st.length - st.buf.len());
            let start = st.buf.len();
            st.buf.resize(start + n, 0);
            r.read_exact(&mut st.buf[start..]).await?;
            self.bytes_read += n as u64;
            if st.buf.len() < st.length {
                self.states.insert(csid, st);
                continue;
            }
            let msg = Message {
                csid,
                timestamp: st.timestamp,
                type_id: st.type_id,
                stream_id: st.stream_id,
                payload: std::mem::take(&mut st.buf),
            };
            self.states.insert(csid, st);
            match msg.type_id {
                MSG_SET_CHUNK_SIZE if msg.payload.len() >= 4 => {
                    let n = u32::from_be_bytes(msg.payload[..4].try_into().unwrap()) & 0x7fff_ffff;
                    self.chunk_size = (n as usize).clamp(1, MAX_MESSAGE);
                }
                MSG_ABORT if msg.payload.len() >= 4 => {
                    let c = u32::from_be_bytes(msg.payload[..4].try_into().unwrap());
                    if let Some(s) = self.states.get_mut(&c) {
                        s.buf.clear();
                    }
                }
                _ => {}
            }
            return Ok(msg);
        }
    }
}

/// メッセージをチャンクにする(いつも fmt 0 で始め、続きは fmt 3)
pub struct ChunkWriter {
    pub chunk_size: usize,
}

impl Default for ChunkWriter {
    fn default() -> Self {
        ChunkWriter { chunk_size: 128 }
    }
}

impl ChunkWriter {
    pub fn encode(&self, m: &Message) -> Vec<u8> {
        let basic = |fmt: u8, out: &mut Vec<u8>| match m.csid {
            c @ 2..=63 => out.push(fmt << 6 | c as u8),
            c @ 64..=319 => out.extend_from_slice(&[fmt << 6, (c - 64) as u8]),
            c => out.extend_from_slice(&[fmt << 6 | 1, ((c - 64) & 0xff) as u8, ((c - 64) >> 8) as u8]),
        };
        let ext = m.timestamp >= 0xff_ffff;
        let mut out = Vec::with_capacity(m.payload.len() + 32);
        basic(0, &mut out);
        let ts = if ext { 0xff_ffff } else { m.timestamp };
        out.extend_from_slice(&ts.to_be_bytes()[1..]);
        out.extend_from_slice(&(m.payload.len() as u32).to_be_bytes()[1..]);
        out.push(m.type_id);
        out.extend_from_slice(&m.stream_id.to_le_bytes());
        if ext {
            out.extend_from_slice(&m.timestamp.to_be_bytes());
        }
        for (i, c) in m.payload.chunks(self.chunk_size.max(1)).enumerate() {
            if i > 0 {
                basic(3, &mut out);
                if ext {
                    out.extend_from_slice(&m.timestamp.to_be_bytes());
                }
            }
            out.extend_from_slice(c);
        }
        out
    }
}

pub fn control(type_id: u8, payload: Vec<u8>) -> Message {
    Message { csid: 2, timestamp: 0, type_id, stream_id: 0, payload }
}

// ---------------------------------------------------------------- サーバー

/// 相手ごとの接続の数を数える. 落とすと数を戻す
struct PerIp {
    map: Arc<Mutex<HashMap<IpAddr, usize>>>,
    ip: IpAddr,
}

impl PerIp {
    /// 数える. 相手の接続が上限に達していれば None
    fn take(map: &Arc<Mutex<HashMap<IpAddr, usize>>>, ip: IpAddr) -> Option<PerIp> {
        let ip = Failures::key(ip);
        let mut g = map.lock();
        let n = g.entry(ip).or_insert(0);
        if *n >= MAX_CONNECTIONS_PER_IP {
            return None;
        }
        *n += 1;
        Some(PerIp { map: map.clone(), ip })
    }
}

impl Drop for PerIp {
    fn drop(&mut self) {
        let mut g = self.map.lock();
        if let Some(n) = g.get_mut(&self.ip) {
            *n -= 1;
            if *n == 0 {
                g.remove(&self.ip);
            }
        }
    }
}

/// RTMP の待ち受け. 接続の数が上限(全体・相手ごと)に達していれば、受けてすぐ切る
pub async fn serve(ctx: Arc<Ctx>, listener: TcpListener) -> std::io::Result<()> {
    let all = Arc::new(Semaphore::new(MAX_CONNECTIONS));
    let per_ip = Arc::new(Mutex::new(HashMap::new()));
    loop {
        let (s, addr) = listener.accept().await?;
        let (Ok(permit), Some(ip)) = (all.clone().try_acquire_owned(), PerIp::take(&per_ip, addr.ip())) else {
            tracing::debug!("RTMP({addr}): 接続が多すぎるので切ります");
            continue;
        };
        let ctx = ctx.clone();
        tokio::spawn(async move {
            if let Err(e) = connection(&ctx, s, addr).await {
                tracing::info!("RTMP({addr}): {e:#}");
            }
            drop((permit, ip));
        });
    }
}

async fn handshake<R: AsyncRead + Unpin, W: AsyncWrite + Unpin>(rd: &mut R, wr: &mut W) -> Result<()> {
    let mut c0c1 = vec![0u8; 1 + HANDSHAKE_SIZE];
    rd.read_exact(&mut c0c1).await?;
    if c0c1[0] != 3 {
        bail!("RTMP の版 {} には対応していません(RTMPE は使えません)", c0c1[0]);
    }
    let mut s = Vec::with_capacity(1 + 2 * HANDSHAKE_SIZE);
    s.push(3);
    s.extend_from_slice(&[0u8; 8]);
    s.extend((0..HANDSHAKE_SIZE - 8).map(|_| rand::random::<u8>()));
    s.extend_from_slice(&c0c1[1..]);
    wr.write_all(&s).await?;
    let mut c2 = vec![0u8; HANDSHAKE_SIZE];
    rd.read_exact(&mut c2).await?;
    Ok(())
}

/// `publish` の名前から (ストリーム名, キー)
fn split_publish_name(ctx: &Ctx, name: &str) -> (String, Option<String>) {
    if let Some((stream, query)) = name.split_once('?') {
        let key = query.split('&').find_map(|kv| kv.strip_prefix("key=")).map(str::to_string);
        if key.is_some() {
            return (stream.to_string(), key);
        }
        return (stream.to_string(), None);
    }
    match ctx.access.stream_for_key(name) {
        Some(stream) => (stream, Some(name.to_string())),
        None => (name.to_string(), None),
    }
}

struct Conn<W> {
    wr: W,
    writer: ChunkWriter,
    acked: u64,
    window: u64,
}

impl<W: AsyncWrite + Unpin> Conn<W> {
    async fn send(&mut self, m: Message) -> Result<()> {
        self.wr.write_all(&self.writer.encode(&m)).await?;
        Ok(())
    }

    async fn command(&mut self, stream_id: u32, values: &[Amf]) -> Result<()> {
        let csid = if stream_id == 0 { 3 } else { 5 };
        let m = Message { csid, timestamp: 0, type_id: MSG_COMMAND_AMF0, stream_id, payload: command(values) };
        self.send(m).await
    }

    async fn on_status(&mut self, level: &str, code: &str, desc: &str) -> Result<()> {
        let info = Amf::object(&[
            ("level", Amf::String(level.into())),
            ("code", Amf::String(code.into())),
            ("description", Amf::String(desc.into())),
        ]);
        self.command(1, &[Amf::String("onStatus".into()), Amf::Number(0.0), Amf::Null, info]).await
    }

    /// 制御のメッセージに答える(Ack・Ping・Window Ack Size)
    async fn control(&mut self, m: &Message, reader: &ChunkReader) -> Result<()> {
        match m.type_id {
            MSG_WINDOW_ACK if m.payload.len() >= 4 => {
                self.window = u32::from_be_bytes(m.payload[..4].try_into().unwrap()).max(1) as u64;
            }
            MSG_USER_CONTROL if m.payload.len() >= 6 && m.payload[..2] == [0, 6] => {
                // Ping → Pong
                let mut p = vec![0, 7];
                p.extend_from_slice(&m.payload[2..6]);
                self.send(control(MSG_USER_CONTROL, p)).await?;
            }
            _ => {}
        }
        if reader.bytes_read - self.acked >= self.window {
            self.acked = reader.bytes_read;
            self.send(control(MSG_ACK, (reader.bytes_read as u32).to_be_bytes().to_vec())).await?;
        }
        Ok(())
    }
}

fn command_args(m: &Message) -> Result<Vec<Amf>> {
    if m.payload.len() > MAX_COMMAND {
        bail!("RTMP のコマンドが大きすぎます({} バイト)", m.payload.len());
    }
    let body = if m.type_id == MSG_COMMAND_AMF3 || m.type_id == MSG_DATA_AMF3 {
        m.payload.get(1..).unwrap_or_default()
    } else {
        &m.payload
    };
    Amf::decode_all(body)
}

/// connect 〜 publish のやり取り. 戻り値は publish の (名前, app). 送る側が publish の前にやめたら None
async fn wait_publish<R: AsyncRead + Unpin, W: AsyncWrite + Unpin>(
    c: &mut Conn<W>,
    reader: &mut ChunkReader,
    rd: &mut R,
) -> Result<Option<(String, String)>> {
    let mut app = String::new();
    // connect 〜 publish(制御のメッセージだけを送り続けて居座れないよう、全体の時間も区切る)
    let publish_deadline = tokio::time::Instant::now() + PUBLISH_TIMEOUT;
    loop {
        let m = tokio::time::timeout_at(publish_deadline, reader.read(rd)).await.context("配信が始まりません")??;
        c.control(&m, reader).await?;
        if m.type_id != MSG_COMMAND_AMF0 && m.type_id != MSG_COMMAND_AMF3 {
            continue;
        }
        let args = command_args(&m)?;
        let (Some(cmd), txn) = (args.first().and_then(Amf::str), args.get(1).and_then(Amf::num).unwrap_or(0.0)) else {
            continue;
        };
        match cmd {
            "connect" => {
                app = args.get(2).and_then(|o| o.get("app")).and_then(Amf::str).unwrap_or_default().to_string();
                c.send(control(MSG_WINDOW_ACK, WINDOW.to_be_bytes().to_vec())).await?;
                let mut bw = WINDOW.to_be_bytes().to_vec();
                bw.push(2);
                c.send(control(MSG_PEER_BANDWIDTH, bw)).await?;
                c.send(control(MSG_SET_CHUNK_SIZE, (OUT_CHUNK as u32).to_be_bytes().to_vec())).await?;
                c.writer.chunk_size = OUT_CHUNK;
                let props = Amf::object(&[
                    ("fmsVer", Amf::String("FMS/3,0,1,123".into())),
                    ("capabilities", Amf::Number(31.0)),
                ]);
                let info = Amf::object(&[
                    ("level", Amf::String("status".into())),
                    ("code", Amf::String("NetConnection.Connect.Success".into())),
                    ("description", Amf::String("Connection succeeded.".into())),
                    ("objectEncoding", Amf::Number(0.0)),
                ]);
                c.command(0, &[Amf::String("_result".into()), Amf::Number(txn), props, info]).await?;
            }
            "releaseStream" | "FCPublish" => {
                c.command(0, &[Amf::String("_result".into()), Amf::Number(txn), Amf::Null, Amf::Undefined]).await?;
            }
            "createStream" => {
                c.command(0, &[Amf::String("_result".into()), Amf::Number(txn), Amf::Null, Amf::Number(1.0)]).await?;
            }
            "publish" => {
                let name = args.get(3).and_then(Amf::str).unwrap_or_default().to_string();
                return Ok(Some((name, app)));
            }
            "deleteStream" | "FCUnpublish" | "closeStream" => return Ok(None),
            _ => {}
        }
    }
}

async fn connection(ctx: &Arc<Ctx>, s: TcpStream, addr: SocketAddr) -> Result<()> {
    s.set_nodelay(true)?;
    let (rd, wr) = s.into_split();
    let mut rd = BufReader::new(rd);
    let mut c = Conn { wr, writer: ChunkWriter::default(), acked: 0, window: WINDOW as u64 };
    tokio::time::timeout(Duration::from_secs(10), handshake(&mut rd, &mut c.wr))
        .await
        .context("ハンドシェイクが終わりません")??;
    let mut reader = ChunkReader { max_message: MAX_MESSAGE_BEFORE_PUBLISH, ..Default::default() };
    let Some((name, app)) = wait_publish(&mut c, &mut reader, &mut rd).await? else { return Ok(()) };

    // キーだけの名前(`?key=` なし)は、キーの当て推量にも使えるので、合わなければ誤りとして数える(Target::Other)
    let key_only = !name.contains('?');
    let ip = Some(addr.ip());
    let failures = &ctx.access.failures;
    let (stream, key) = split_publish_name(ctx, &name);
    let started = if key_only && failures.blocked(ip, &Target::Other) {
        Err(Reject::TooMany)
    } else {
        let guessed = key_only && key.is_none();
        let r = Live::start(ctx, Ingest::Rtmp, &stream, Some(addr), key, Some(AudioCodec::Aac)).await;
        if guessed && matches!(r, Err(Reject::BadName | Reject::Unauthorized(_))) {
            failures.fail(ip, Target::Other);
        }
        r
    };
    let live = match started {
        Ok(l) => l,
        Err(r) => {
            let code = match r {
                Reject::Busy(_) => "NetStream.Publish.BadName",
                Reject::BadName => "NetStream.Publish.BadName",
                _ => "NetStream.Publish.Unauthorized",
            };
            let _ = c.on_status("error", code, &r.to_string()).await;
            let _ = c.wr.flush().await;
            bail!("配信を断りました({stream}): {r}");
        }
    };
    reader.max_message = MAX_MESSAGE;
    tracing::info!("RTMP: {stream} を受け取ります({addr}、app {app})");
    // Stream Begin と Publish.Start
    c.send(control(MSG_USER_CONTROL, vec![0, 0, 0, 0, 0, 1])).await?;
    c.on_status("status", "NetStream.Publish.Start", &format!("{stream} を受け取ります")).await?;

    let mut media = Media::new(&live);
    let stop = live.stopped();
    tokio::pin!(stop);
    let reason: String = loop {
        let m = tokio::select! {
            r = tokio::time::timeout(READ_TIMEOUT, reader.read(&mut rd)) => match r {
                Ok(Ok(m)) => m,
                Ok(Err(e)) => break format!("接続が切れました: {e:#}"),
                Err(_) => break "何も届かなくなりました".into(),
            },
            // TCP が切れたと分かるまで待たない(制御のメッセージだけ届き続けるときも).
            // 映像と音声はこのループでしか届かないので、ここで起きたら必ず MEDIA_TIMEOUT を過ぎている
            _ = tokio::time::sleep(MEDIA_TIMEOUT.saturating_sub(live.stream().media_idle())) => {
                break "映像も音声も届かなくなりました".into();
            }
            r = &mut stop => break r,
        };
        c.control(&m, &reader).await?;
        match m.type_id {
            MSG_VIDEO => media.video(&m),
            MSG_AUDIO => media.audio(&m),
            MSG_DATA_AMF0 | MSG_DATA_AMF3 => {
                if let Ok(args) = command_args(&m)
                    && let Some(meta) = args.iter().find(|a| matches!(a, Amf::Object(_)))
                {
                    let g = |k: &str| meta.get(k).and_then(Amf::num).unwrap_or(0.0);
                    let enc = meta.get("encoder").and_then(Amf::str).unwrap_or("");
                    tracing::info!(
                        "RTMP: {stream} のメタデータ: {}x{} {}fps、映像 {}kbps、音声 {}kbps、{enc}",
                        g("width"),
                        g("height"),
                        g("framerate"),
                        g("videodatarate"),
                        g("audiodatarate")
                    );
                }
            }
            MSG_COMMAND_AMF0 | MSG_COMMAND_AMF3 => {
                let args = command_args(&m).unwrap_or_default();
                if let Some("deleteStream" | "FCUnpublish" | "closeStream") = args.first().and_then(Amf::str) {
                    break "配信する側が終えました".into();
                }
            }
            _ => {}
        }
    };
    tracing::info!("RTMP: {stream} を終えます: {reason}");
    let _ = c.on_status("status", "NetStream.Unpublish.Success", &reason).await;
    Ok(())
}

/// FLV の映像・音声を Hub に流す
struct Media {
    video: VideoIn,
    length_size: usize,
    aac: AudioIn,
    aac_cfg: Option<AacConfig>,
    opus: Option<AacToOpus>,
    stream: Arc<crate::streams::Stream>,
    /// 時間軸の 0(最初のメッセージの FLV の時刻)
    base: Option<u32>,
    warned: bool,
}

impl Media {
    fn new(live: &Live) -> Media {
        let stream = live.stream().clone();
        Media {
            video: VideoIn::new(&stream),
            length_size: 4,
            aac: AudioIn::new(&stream, AudioCodec::Aac, TrackInfo::default()),
            aac_cfg: None,
            opus: None,
            stream,
            base: None,
            warned: false,
        }
    }

    fn time_us(&mut self, ts: u32) -> i64 {
        let base = *self.base.get_or_insert(ts);
        // RTMP の時刻は 32 ビットのミリ秒(約 49.7 日で一周). 最初のものからの経過として読む(少し前に戻るものだけ負)
        let d = ts.wrapping_sub(base);
        if d > u32::MAX - 60_000 { d as i32 as i64 * 1000 } else { d as i64 * 1000 }
    }

    fn warn_once(&mut self, what: &str) {
        if !self.warned {
            self.warned = true;
            tracing::warn!("RTMP: {} の {what} は受け取れません(H.264 と AAC だけ)", self.stream.name);
        }
    }

    fn video(&mut self, m: &Message) {
        let p = &m.payload;
        if p.len() < 5 {
            return;
        }
        if p[0] & 0x80 != 0 || p[0] & 0x0f != 7 {
            self.warn_once("映像の形式");
            return;
        }
        let dts = self.time_us(m.timestamp);
        let cts = (((p[2] as i32) << 16 | (p[3] as i32) << 8 | p[4] as i32) << 8) >> 8;
        match p[1] {
            0 => match AvcConfig::parse(&p[5..]) {
                Ok(c) => {
                    self.length_size = c.length_size;
                    self.video.set_parameter_sets(c.sps.first().map(Vec::as_slice), c.pps.first().map(Vec::as_slice));
                }
                Err(e) => tracing::warn!("RTMP: AVC の設定を読めません: {e:#}"),
            },
            1 => match h264::split_avcc(&p[5..], self.length_size) {
                Ok(nals) if !nals.is_empty() => {
                    let au = h264::annexb(nals);
                    self.video.push(dts + cts as i64 * 1000, dts, &au, Instant::now());
                }
                Ok(_) => {}
                Err(e) => tracing::debug!("RTMP: 映像を読めません: {e:#}"),
            },
            _ => {}
        }
    }

    fn audio(&mut self, m: &Message) {
        let p = &m.payload;
        if p.len() < 2 {
            return;
        }
        if p[0] >> 4 != 10 {
            self.warn_once("音声の形式");
            return;
        }
        let pts = self.time_us(m.timestamp);
        match p[1] {
            0 => match AacConfig::parse(&p[2..]) {
                Ok(c) => {
                    if self.aac_cfg != Some(c) {
                        tracing::info!(
                            "RTMP: {} の音声 {} {}Hz {}ch",
                            self.stream.name,
                            c.codec(),
                            c.sample_rate,
                            c.channels
                        );
                        self.aac.set_info(TrackInfo {
                            codec: c.codec(),
                            sample_rate: c.sample_rate,
                            channels: c.channels,
                            config: Some(Bytes::copy_from_slice(&p[2..])),
                            ..Default::default()
                        });
                        self.opus = match AacToOpus::new(&self.stream, &p[2..]) {
                            Ok(o) => Some(o),
                            Err(e) => {
                                tracing::warn!("RTMP: {e:#}");
                                None
                            }
                        };
                        self.aac_cfg = Some(c);
                    }
                }
                Err(e) => tracing::warn!("RTMP: AAC の設定を読めません: {e:#}"),
            },
            1 => {
                let Some(cfg) = self.aac_cfg else { return };
                let now = Instant::now();
                let dur = 1024 * 1_000_000 / cfg.sample_rate.max(1) as i64;
                self.aac.push(pts, dur, Bytes::copy_from_slice(&p[2..]), now);
                if let Some(o) = self.opus.as_mut() {
                    o.push(pts, &p[2..], now);
                }
            }
            _ => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn amf_roundtrip() {
        let v = vec![
            Amf::String("connect".into()),
            Amf::Number(1.0),
            Amf::object(&[("app", Amf::String("live".into())), ("fpad", Amf::Bool(false))]),
            Amf::Null,
            Amf::Array(vec![Amf::Number(2.0)]),
        ];
        let b = command(&v);
        assert_eq!(Amf::decode_all(&b).unwrap(), v);
        assert_eq!(v[2].get("app").and_then(Amf::str), Some("live"));
        // ECMA Array は Object として読む
        let ecma = [8, 0, 0, 0, 1, 0, 1, b'w', 0, 0x40, 0x94, 0, 0, 0, 0, 0, 0, 0, 0, 9];
        assert_eq!(Amf::decode_all(&ecma).unwrap()[0].get("w").and_then(Amf::num), Some(1280.0));
        assert!(Amf::decode_all(&[2, 0, 5, b'a']).is_err());
    }

    #[tokio::test]
    async fn chunks_roundtrip() {
        // 大きなメッセージ(複数のチャンク)・拡張タイムスタンプ・fmt 3 の新しいメッセージ・チャンクの大きさの変更
        let w = ChunkWriter { chunk_size: 100 };
        let big = Message {
            csid: 6,
            timestamp: 0x0100_0000,
            type_id: 9,
            stream_id: 1,
            payload: (0..1000).map(|i| i as u8).collect(),
        };
        let small = Message { csid: 300, timestamp: 5, type_id: 8, stream_id: 1, payload: vec![1, 2, 3] };
        let mut bytes = w.encode(&big);
        bytes.extend(w.encode(&small));
        // 同じ csid で、fmt 1 の後の fmt 3(時刻は前の差を足す)
        bytes.extend([0x46, 0, 0, 10, 0, 0, 1, 9, 0xaa]);
        bytes.extend([0xc6, 0xbb]);
        let chunk_size = control(MSG_SET_CHUNK_SIZE, 4096u32.to_be_bytes().to_vec());
        bytes.extend(w.encode(&chunk_size));
        let after = Message { payload: vec![7; 3000], ..small.clone() };
        bytes.extend(ChunkWriter { chunk_size: 4096 }.encode(&after));
        let mut r = ChunkReader { chunk_size: 100, ..Default::default() };
        let mut s = &bytes[..];
        assert_eq!(r.read(&mut s).await.unwrap(), big);
        assert_eq!(r.read(&mut s).await.unwrap(), small);
        let a = r.read(&mut s).await.unwrap();
        assert_eq!((a.timestamp, a.payload.as_slice()), (0x0100_0000 + 10, &[0xaa][..]));
        let b = r.read(&mut s).await.unwrap();
        assert_eq!((b.timestamp, b.payload.as_slice()), (0x0100_0000 + 20, &[0xbb][..]));
        assert_eq!(r.read(&mut s).await.unwrap().type_id, MSG_SET_CHUNK_SIZE);
        assert_eq!(r.read(&mut s).await.unwrap(), after);
        assert_eq!(r.bytes_read, bytes.len() as u64);
    }

    #[tokio::test]
    async fn chunk_limits() {
        let w = ChunkWriter { chunk_size: 128 };
        // 配信を許可する前は大きなメッセージを断る
        let big = Message { csid: 3, timestamp: 0, type_id: MSG_COMMAND_AMF0, stream_id: 0, payload: vec![5; 100_000] };
        let bytes = w.encode(&big);
        let mut r = ChunkReader { max_message: MAX_MESSAGE_BEFORE_PUBLISH, ..Default::default() };
        assert!(r.read(&mut &bytes[..]).await.is_err());
        assert!(ChunkReader::default().read(&mut &bytes[..]).await.is_ok());
        // 大きなコマンドは読まない(小さな値を並べると、読んだときにメモリが何倍にもなる)
        assert!(command_args(&big).is_err());
        // チャンクストリームを増やし続けて、途中のメッセージを溜めさせない
        let mut bytes = vec![];
        for csid in 3..3 + MAX_CHUNK_STREAMS as u32 + 1 {
            let m = Message { csid, timestamp: 0, type_id: MSG_AUDIO, stream_id: 1, payload: vec![0; 1000] };
            // 最初のチャンク(基本ヘッダー + メッセージヘッダー 11 バイト + 128 バイト)だけ送る
            let first = if csid < 64 { 1 } else { 2 } + 11 + 128;
            bytes.extend_from_slice(&w.encode(&m)[..first]);
        }
        let mut r = ChunkReader::default();
        let e = r.read(&mut &bytes[..]).await.unwrap_err();
        assert!(e.to_string().contains("チャンクストリーム"), "{e}");
    }
}
