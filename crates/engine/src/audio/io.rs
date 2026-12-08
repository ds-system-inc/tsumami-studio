//! 音声デバイスとの入出力(cpal).
//!
//! cpal のストリームはスレッドをまたいで渡せない(OS による)ので、専用のスレッドで作って持ち続ける.
//! 入力はデバイスごとに 1 本だけ開き(OS によっては同じデバイスを 2 回開けないため)、チャネルごとの「端子の取り出し」
//! ([`InputPick`])に分けてから、それぞれリサンプルしてエンジン(48kHz)のリングバッファに入れる.
//! 出力はリングバッファ(48kHz ステレオ)から取り出して、デバイスのレートとチャネル数に変換する.

use std::collections::{HashMap, VecDeque};
use std::sync::Arc;

use anyhow::{Context, Result, anyhow};
use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};
use cpal::{FromSample, Sample, SizedSample};
use parking_lot::Mutex;

use super::RATE;
use super::bus::InputPick;
use super::resample::Resampler;

/// 入出力デバイスの一覧
#[derive(Debug, Clone, serde::Serialize)]
pub struct Devices {
    pub inputs: Vec<String>,
    /// 入力デバイスの端子の数(`inputs` と同じ順)
    pub input_channels: Vec<u16>,
    pub outputs: Vec<String>,
    pub default_input: Option<String>,
    pub default_output: Option<String>,
}

fn name_of(d: &cpal::Device) -> String {
    d.description().map(|x| x.name().to_string()).unwrap_or_else(|_| "?".into())
}

pub fn list_devices() -> Devices {
    let host = cpal::default_host();
    let (inputs, input_channels) = host
        .input_devices()
        .map(|it| it.map(|d| (name_of(&d), d.default_input_config().map(|c| c.channels()).unwrap_or(1))).unzip())
        .unwrap_or_default();
    let outputs = host.output_devices().map(|it| it.map(|d| name_of(&d)).collect()).unwrap_or_default();
    Devices {
        inputs,
        input_channels,
        outputs,
        default_input: host.default_input_device().map(|d| name_of(&d)),
        default_output: host.default_output_device().map(|d| name_of(&d)),
    }
}

/// サンプルのリングバッファ(interleaved, 48kHz)
pub struct Ring {
    pub channels: usize,
    buf: Mutex<VecDeque<f32>>,
}

impl Ring {
    pub fn new(channels: usize) -> Arc<Ring> {
        Arc::new(Ring { channels, buf: Mutex::new(VecDeque::with_capacity(RATE as usize)) })
    }

    pub fn push(&self, s: &[f32]) {
        let mut b = self.buf.lock();
        b.extend(s.iter().copied());
        // 1 秒以上溜まったら古いものを捨てる(読む側が止まっているとき)
        let max = RATE as usize * self.channels;
        if b.len() > max {
            let n = b.len() - max;
            b.drain(..n);
        }
    }

    /// n サンプル取り出す. 足りなければ足りない分を 0 で埋め false を返す
    pub fn pop_into(&self, out: &mut [f32]) -> bool {
        let mut b = self.buf.lock();
        let n = out.len().min(b.len());
        for (o, v) in out.iter_mut().zip(b.drain(..n)) {
            *o = v;
        }
        out[n..].fill(0.0);
        n == out.len()
    }

    pub fn len_frames(&self) -> usize {
        self.buf.lock().len() / self.channels
    }

    /// 先頭から n フレーム捨てる
    pub fn skip_frames(&self, n: usize) {
        let mut b = self.buf.lock();
        let k = (n * self.channels).min(b.len());
        b.drain(..k);
    }

    pub fn clear(&self) {
        self.buf.lock().clear();
    }
}

enum Cmd {
    OpenInput {
        key: String,
        device: Option<String>,
        pick: InputPick,
        ring: Arc<Ring>,
        reply: crossbeam_channel::Sender<Result<String>>,
    },
    CloseInput {
        key: String,
    },
    OpenOutput {
        device: Option<String>,
        ring: Arc<Ring>,
        reply: crossbeam_channel::Sender<Result<String>>,
    },
}

/// 入出力のストリームを持つスレッド
#[derive(Clone)]
pub struct Io {
    tx: crossbeam_channel::Sender<Cmd>,
}

impl Io {
    pub fn start() -> Io {
        let (tx, rx) = crossbeam_channel::unbounded::<Cmd>();
        std::thread::Builder::new()
            .name("audio-io".into())
            .spawn(move || {
                // デバイス名 → 開いている入力(端子ごとの取り出しを共有する)
                let mut inputs: HashMap<String, OpenInput> = HashMap::new();
                // 出力は 1 つだけ(持っている間だけ鳴る)
                let mut output: Vec<cpal::Stream> = vec![];
                for c in rx {
                    match c {
                        Cmd::OpenInput { key, device, pick, ring, reply } => {
                            close_tap(&mut inputs, &key);
                            let _ = reply.send(add_tap(&mut inputs, key, device.as_deref(), pick, ring));
                        }
                        Cmd::CloseInput { key } => close_tap(&mut inputs, &key),
                        Cmd::OpenOutput { device, ring, reply } => {
                            output.clear();
                            let r = open_output(device.as_deref(), ring).map(|(s, name)| {
                                output.push(s);
                                name
                            });
                            let _ = reply.send(r);
                        }
                    }
                }
            })
            .expect("audio-io スレッドを起動できません");
        Io { tx }
    }

    /// 入力を開く(同じデバイスがもう開いていれば、端子の取り出しを足す). 戻り値は実際に開いたデバイス名
    pub fn open_input(&self, key: &str, device: Option<String>, pick: InputPick, ring: Arc<Ring>) -> Result<String> {
        let (reply, r) = crossbeam_channel::bounded(1);
        self.tx.send(Cmd::OpenInput { key: key.into(), device, pick, ring, reply })?;
        r.recv()?
    }

    pub fn close_input(&self, key: &str) {
        let _ = self.tx.send(Cmd::CloseInput { key: key.into() });
    }

    pub fn open_output(&self, device: Option<String>, ring: Arc<Ring>) -> Result<String> {
        let (reply, r) = crossbeam_channel::bounded(1);
        self.tx.send(Cmd::OpenOutput { device, ring, reply })?;
        r.recv()?
    }
}

fn find_device(host: &cpal::Host, name: Option<&str>, input: bool) -> Result<cpal::Device> {
    match name {
        Some(n) if !n.is_empty() => {
            let mut it: Box<dyn Iterator<Item = cpal::Device>> =
                if input { Box::new(host.input_devices()?) } else { Box::new(host.output_devices()?) };
            it.find(|d| name_of(d) == n).ok_or_else(|| anyhow!("デバイスが見つかりません: {n}"))
        }
        _ => if input { host.default_input_device() } else { host.default_output_device() }
            .ok_or_else(|| anyhow!("既定のデバイスがありません")),
    }
}

/// 遅延を小さくするため、デバイスが許せばバッファを小さくする
fn low_latency(config: &cpal::SupportedStreamConfig) -> cpal::StreamConfig {
    let mut c = config.config();
    if let cpal::SupportedBufferSize::Range { min, max } = config.buffer_size() {
        // 目安: 約 5ms
        let want = (config.sample_rate() / 200).clamp(*min, *max);
        c.buffer_size = cpal::BufferSize::Fixed(want);
    }
    c
}

/// 入力から 1 つのチャネルへの取り出し
struct Tap {
    key: String,
    pick: InputPick,
    ring: Arc<Ring>,
    rs: Resampler,
    picked: Vec<f32>,
    out: Vec<f32>,
}

/// 開いている入力デバイス
struct OpenInput {
    _stream: cpal::Stream,
    channels: usize,
    rate: u32,
    taps: Arc<Mutex<Vec<Tap>>>,
}

fn close_tap(inputs: &mut HashMap<String, OpenInput>, key: &str) {
    inputs.retain(|name, i| {
        i.taps.lock().retain(|t| t.key != key);
        let keep = !i.taps.lock().is_empty();
        if !keep {
            tracing::info!("音声入力を閉じました: {name}");
        }
        keep
    });
}

fn add_tap(
    inputs: &mut HashMap<String, OpenInput>,
    key: String,
    device: Option<&str>,
    pick: InputPick,
    ring: Arc<Ring>,
) -> Result<String> {
    if ring.channels != pick.channels() {
        return Err(anyhow!("リングのチャネル数が端子と合いません"));
    }
    let host = cpal::default_host();
    let dev = find_device(&host, device, true)?;
    // 既定のデバイスも名前で引く(名前で開いたチャネルと同じデバイスを 2 回開かないように)
    let name = name_of(&dev);
    if !inputs.contains_key(&name) {
        inputs.insert(name.clone(), open_input(&dev, &name)?);
    }
    let input = &inputs[&name];
    if !pick.fits(input.channels) {
        let n = input.channels;
        if input.taps.lock().is_empty() {
            inputs.remove(&name);
        }
        return Err(anyhow!("端子 {} はありません({name} の入力は {n} 本)", pick.label()));
    }
    let rs = Resampler::new(input.rate, RATE, pick.channels());
    input.taps.lock().push(Tap { key, pick, ring, rs, picked: vec![], out: vec![] });
    Ok(name)
}

fn open_input(dev: &cpal::Device, name: &str) -> Result<OpenInput> {
    let supported = dev.default_input_config().context("入力の設定を読めません")?;
    let config = low_latency(&supported);
    let taps: Arc<Mutex<Vec<Tap>>> = Arc::new(Mutex::new(vec![]));
    let stream = match supported.sample_format() {
        cpal::SampleFormat::F32 => build_input::<f32>(dev, &config, taps.clone())?,
        cpal::SampleFormat::I16 => build_input::<i16>(dev, &config, taps.clone())?,
        cpal::SampleFormat::I32 => build_input::<i32>(dev, &config, taps.clone())?,
        cpal::SampleFormat::U16 => build_input::<u16>(dev, &config, taps.clone())?,
        other => return Err(anyhow!("対応していない形式です: {other:?}")),
    };
    stream.play()?;
    tracing::info!("音声入力を開きました: {name} ({} ch, {} Hz)", config.channels, config.sample_rate);
    Ok(OpenInput { _stream: stream, channels: config.channels as usize, rate: config.sample_rate, taps })
}

fn build_input<T>(dev: &cpal::Device, config: &cpal::StreamConfig, taps: Arc<Mutex<Vec<Tap>>>) -> Result<cpal::Stream>
where
    T: SizedSample,
    f32: FromSample<T>,
{
    let in_ch = config.channels as usize;
    let mut conv: Vec<f32> = vec![];
    let stream = dev.build_input_stream(
        *config,
        move |data: &[T], _: &cpal::InputCallbackInfo| {
            conv.clear();
            conv.extend(data.iter().map(|v| f32::from_sample(*v)));
            for t in taps.lock().iter_mut() {
                t.picked.clear();
                t.pick.extract(&conv, in_ch, &mut t.picked);
                t.out.clear();
                t.rs.process(&t.picked, &mut t.out);
                t.ring.push(&t.out);
            }
        },
        |e| tracing::warn!("音声入力のエラー: {e}"),
        None,
    )?;
    Ok(stream)
}

fn open_output(device: Option<&str>, ring: Arc<Ring>) -> Result<(cpal::Stream, String)> {
    let host = cpal::default_host();
    let dev = find_device(&host, device, false)?;
    let name = name_of(&dev);
    let supported = dev.default_output_config().context("出力の設定を読めません")?;
    let config = low_latency(&supported);
    let stream = match supported.sample_format() {
        cpal::SampleFormat::F32 => build_output::<f32>(&dev, &config, ring)?,
        cpal::SampleFormat::I16 => build_output::<i16>(&dev, &config, ring)?,
        cpal::SampleFormat::I32 => build_output::<i32>(&dev, &config, ring)?,
        cpal::SampleFormat::U16 => build_output::<u16>(&dev, &config, ring)?,
        other => return Err(anyhow!("対応していない形式です: {other:?}")),
    };
    stream.play()?;
    tracing::info!("音声出力を開きました: {name} ({} ch, {} Hz)", config.channels, config.sample_rate);
    Ok((stream, name))
}

fn build_output<T>(dev: &cpal::Device, config: &cpal::StreamConfig, ring: Arc<Ring>) -> Result<cpal::Stream>
where
    T: SizedSample + FromSample<f32>,
{
    let out_ch = config.channels as usize;
    let rate = config.sample_rate;
    // エンジン(48kHz)→ デバイスのレート
    let mut rs = Resampler::new(RATE, rate, 2);
    let mut pending: VecDeque<f32> = VecDeque::new();
    let mut tmp = vec![0f32; 0];
    let mut conv: Vec<f32> = vec![];
    let stream = dev.build_output_stream(
        *config,
        move |data: &mut [T], _: &cpal::OutputCallbackInfo| {
            let frames = data.len() / out_ch;
            // 必要な分だけリングから取り出して変換する
            while pending.len() / 2 < frames {
                let need = ((frames - pending.len() / 2) as f64 * RATE as f64 / rate as f64).ceil() as usize + 1;
                tmp.resize(need * 2, 0.0);
                ring.pop_into(&mut tmp);
                conv.clear();
                rs.process(&tmp, &mut conv);
                pending.extend(conv.iter().copied());
            }
            for f in data.chunks_exact_mut(out_ch) {
                let l = pending.pop_front().unwrap_or(0.0);
                let r = pending.pop_front().unwrap_or(0.0);
                for (i, s) in f.iter_mut().enumerate() {
                    let v = match i {
                        0 => l,
                        1 => r,
                        _ => 0.0,
                    };
                    *s = T::from_sample(v.clamp(-1.0, 1.0));
                }
            }
        },
        {
            let mut last = None::<std::time::Instant>;
            move |e| {
                // 途切れ(アンダーラン)は続けて起きるので、警告は 10 秒に 1 回だけ
                if last.is_none_or(|t| t.elapsed() > std::time::Duration::from_secs(10)) {
                    last = Some(std::time::Instant::now());
                    tracing::warn!("音声出力のエラー: {e}");
                }
            }
        },
        None,
    )?;
    Ok(stream)
}

/// サンプル形式の変換が使えることの確認用(未使用の警告を避ける)
#[allow(dead_code)]
fn _assert_sample<T: Sample>() {}
