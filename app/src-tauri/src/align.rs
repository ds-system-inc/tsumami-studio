//! 位置をそろえた書き出し(docs/05-recording.md).
//!
//! 同じ収録(`session.json` の `session` が同じもの)の、自分の分と受け取った各参加者の分を集め、
//! 共通時刻で先頭をそろえ、長さもそろえたファイルを `<収録のフォルダ>/aligned/` に書く.
//! - 音声: 開始時刻のずれは先頭の無音の足し引き、ドリフトはリサンプル(engine の 3 次エルミート補間)で補正する
//! - 映像: FFmpeg があれば、タイムスタンプを時計のずれの分だけ伸び縮みさせ、先頭を黒で埋めて MKV に書き直す
//!   (符号化は OpenH264. FFmpeg は復号・フィルター・多重化だけに使う)
//! - マーカー: 全員の分を合わせ、書き出しの先頭からの時刻で `markers.txt`(Audacity のラベル)と
//!   `chapters.ffmetadata`(FFmpeg のメタデータ)に書き、映像の MKV にはチャプターとして入れる

use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use anyhow::{Context, Result, bail};
use tsumami_engine::audio::resample::Resampler;

use crate::recording::{Marker, SessionMeta, upsert_marker};
use crate::text::{prefix, safe_name};

/// 書き出しのサンプリングレート
const RATE: f64 = 48_000.0;
/// 書き出す長さの上限(共通時刻, マイクロ秒. 24 時間)
const MAX_LEN_US: f64 = 24.0 * 3.6e9;
/// 一度に読む・変換するフレーム数
const BLOCK: usize = 48_000;

/// そろえる 1 本のファイル
struct Track {
    path: PathBuf,
    out: String,
    video: bool,
    /// 最初のサンプル(フレーム)の共通時刻(マイクロ秒)
    start_us: f64,
    /// 音声: 共通時刻の 1 秒あたりのサンプル数. 映像: 共通時刻の 1 秒あたりの、自分の時計の秒数の逆数
    rate: f64,
    /// 共通時刻での長さ(マイクロ秒. 映像は分からないので 0)
    len_us: f64,
}

/// session.json を探す(収録のフォルダの下を全部)
fn find_metas(root: &Path, session: &str) -> Vec<(PathBuf, SessionMeta)> {
    let mut out = vec![];
    let mut stack = vec![root.to_path_buf()];
    while let Some(d) = stack.pop() {
        for e in std::fs::read_dir(&d).into_iter().flatten().flatten() {
            let p = e.path();
            if p.is_dir() {
                stack.push(p);
            } else if p.file_name().is_some_and(|n| n == "session.json") {
                let m = std::fs::read(&p).ok().and_then(|b| serde_json::from_slice::<SessionMeta>(&b).ok());
                if let Some(m) = m.filter(|m| m.session == session) {
                    out.push((d.clone(), m));
                }
            }
        }
    }
    // 同じ人の分が 2 か所にあれば(自分の分を自分に送ったなど)1 つにする
    out.sort_by(|a, b| a.0.cmp(&b.0));
    out.dedup_by(|a, b| a.1.user_id == b.1.user_id);
    out
}

fn tracks(metas: &[(PathBuf, SessionMeta)]) -> Vec<Track> {
    let mut out = vec![];
    for (dir, m) in metas {
        let dup = metas.iter().filter(|(_, o)| o.nickname == m.nickname).count() > 1;
        let who =
            if dup { format!("{}_{}", safe_name(&m.nickname), prefix(&m.user_id, 6)) } else { safe_name(&m.nickname) };
        for f in &m.files {
            // 受け取った session.json は相手が書いたものなので、収録のフォルダの外(絶対パス・「..」)は読まない
            let inside = Path::new(&f.file).components().all(|c| matches!(c, std::path::Component::Normal(_)));
            if !inside {
                tracing::warn!("{}: 収録のフォルダの外を指すファイルは使いません: {}", dir.display(), f.file);
                continue;
            }
            let path = dir.join(&f.file);
            if !path.exists() {
                continue;
            }
            let video = f.kind == "video";
            if video && path.extension().is_some_and(|e| e != "mkv") {
                // 生の H.264 にはタイムスタンプがないので、そろえられない
                continue;
            }
            let rate = match (&m.drift, video) {
                (Some(d), false) => d.audio_rate,
                (Some(d), true) => 1.0 + d.clock_ppm * 1e-6,
                (None, false) => RATE,
                (None, true) => 1.0,
            };
            let len_us = if video {
                0.0
            } else {
                match hound::WavReader::open(&path) {
                    Ok(r) => r.duration() as f64 / rate * 1e6,
                    Err(_) => continue,
                }
            };
            let name = Path::new(&f.file).file_name().map(|n| n.to_string_lossy().to_string()).unwrap_or_default();
            out.push(Track { path, out: format!("{who}-{name}"), video, start_us: f.start_us as f64, rate, len_us });
        }
    }
    out
}

/// 書き出す長さ(サンプル数). 時刻は相手が書いた session.json からも来るので、長すぎる(ディスクを埋める)ものは断る
fn export_len(t0: f64, end: f64) -> Result<usize> {
    if !(end - t0).is_finite() || end - t0 > MAX_LEN_US {
        bail!("収録の長さが {:.0} 時間を超えています(時刻が正しくない session.json があります)", MAX_LEN_US / 3.6e9);
    }
    Ok(((end - t0) / 1e6 * RATE).round().max(0.0) as usize)
}

/// 収録のフォルダ dir の収録を、位置をそろえて書き出す. 書き出したフォルダを返す
pub fn export(root: &Path, dir: &Path) -> Result<PathBuf> {
    let meta: SessionMeta = serde_json::from_slice(
        &std::fs::read(dir.join("session.json")).context("このフォルダには session.json がありません")?,
    )?;
    let metas = find_metas(root, &meta.session);
    let tracks = tracks(&metas);
    if tracks.is_empty() {
        bail!("書き出せるファイルがありません");
    }
    let t0 = tracks.iter().map(|t| t.start_us).fold(f64::INFINITY, f64::min);
    let mut end = tracks.iter().filter(|t| !t.video).map(|t| t.start_us + t.len_us).fold(f64::NEG_INFINITY, f64::max);
    if !end.is_finite() {
        end = metas.iter().filter_map(|(_, m)| m.stopped_us).max().context("収録の終わりが分かりません")? as f64;
    }
    let len = export_len(t0, end)?;
    let out_dir = dir.join("aligned");
    std::fs::create_dir_all(&out_dir)?;
    // マーカー: 自分の session.json の名前を優先して、全員の分を合わせる
    let mut markers: Vec<Marker> = vec![];
    for m in meta.markers.iter().chain(metas.iter().flat_map(|(_, m)| m.markers.iter())) {
        if !markers.iter().any(|x| x.id == m.id) {
            upsert_marker(&mut markers, m.clone());
        }
    }
    let rows = marker_rows(&markers, t0, len as f64 / RATE);
    let chapters = out_dir.join("chapters.ffmetadata");
    if rows.is_empty() {
        let _ = std::fs::remove_file(out_dir.join("markers.txt"));
        let _ = std::fs::remove_file(&chapters);
    } else {
        std::fs::write(out_dir.join("markers.txt"), audacity_labels(&rows))?;
        std::fs::write(&chapters, ffmetadata(&rows, len as f64 / RATE))?;
    }
    let chapters = (!rows.is_empty()).then_some(chapters.as_path());
    tracing::info!(
        "位置をそろえて書き出します: {} 本、{:.1} 秒 → {}",
        tracks.len(),
        len as f64 / RATE,
        out_dir.display()
    );
    for t in &tracks {
        let r = if t.video {
            export_video(t, t0, len as f64 / RATE, &out_dir, chapters)
        } else {
            export_audio(t, t0, len, &out_dir)
        };
        if let Err(e) = r {
            tracing::warn!("{} を書き出せません: {e:#}", t.path.display());
        }
    }
    Ok(out_dir)
}

/// 書き出しに入れるマーカー: (書き出しの先頭からの秒, 名前). 書き出しの範囲の外のものは除く
pub fn marker_rows(markers: &[Marker], t0_us: f64, total_s: f64) -> Vec<(f64, String)> {
    let mut v: Vec<(f64, String)> = markers
        .iter()
        .map(|m| {
            let name = if m.name.trim().is_empty() { "印".to_string() } else { m.name.clone() };
            ((m.time_us as f64 - t0_us) / 1e6, name)
        })
        .filter(|(t, _)| (0.0..=total_s).contains(t))
        .collect();
    v.sort_by(|a, b| a.0.total_cmp(&b.0));
    v
}

/// Audacity のラベルの形(開始・終わりの秒と名前をタブで区切る. 点のラベルなので開始 = 終わり)
pub fn audacity_labels(rows: &[(f64, String)]) -> String {
    rows.iter().map(|(t, n)| format!("{t:.6}\t{t:.6}\t{}\n", n.replace(['\t', '\n', '\r'], " "))).collect()
}

/// FFmpeg のメタデータの形のチャプター(ミリ秒. 各チャプターは次のマーカーか終わりまで)
pub fn ffmetadata(rows: &[(f64, String)], total_s: f64) -> String {
    let esc = |s: &str| {
        s.chars()
            .filter(|c| *c != '\r')
            .flat_map(|c| if matches!(c, '=' | ';' | '#' | '\\' | '\n') { vec!['\\', c] } else { vec![c] })
            .collect::<String>()
    };
    let ms = |t: f64| (t * 1000.0).round() as i64;
    let mut out = String::from(";FFMETADATA1\n");
    for (i, (t, n)) in rows.iter().enumerate() {
        let end = rows.get(i + 1).map_or(total_s, |r| r.0);
        out +=
            &format!("[CHAPTER]\nTIMEBASE=1/1000\nSTART={}\nEND={}\ntitle={}\n", ms(*t), ms(end).max(ms(*t)), esc(n));
    }
    out
}

fn export_audio(t: &Track, t0: f64, len: usize, out_dir: &Path) -> Result<()> {
    let mut r = hound::WavReader::open(&t.path)?;
    let spec = r.spec();
    let ch = spec.channels as usize;
    let max = (1i64 << (spec.bits_per_sample - 1)) as f32;
    let out_spec = hound::WavSpec {
        channels: spec.channels,
        sample_rate: RATE as u32,
        bits_per_sample: 24,
        sample_format: hound::SampleFormat::Int,
    };
    let mut w = hound::WavWriter::create(out_dir.join(&t.out), out_spec)?;
    let mut samples = r.samples::<i32>();
    let input = std::iter::from_fn(|| {
        let block: Vec<f32> =
            samples.by_ref().take(BLOCK * ch).filter_map(|s| s.ok()).map(|s| s as f32 / max).collect();
        (!block.is_empty()).then_some(block)
    });
    let omax = 8_388_607.0f32;
    let mut err = None;
    align(input, ch, t.start_us - t0, t.rate, len, |out| {
        if err.is_some() {
            return;
        }
        for s in out {
            if let Err(e) = w.write_sample((s.clamp(-1.0, 1.0) * omax) as i32) {
                err = Some(e);
                return;
            }
        }
    });
    if let Some(e) = err {
        return Err(e.into());
    }
    w.finalize()?;
    Ok(())
}

/// 音声 1 本を、共通時刻 t0 から 48kHz で len フレームの位置にそろえる.
/// lead_us: 最初のサンプルの、t0 からの遅れ(マイクロ秒). rate: 共通時刻の 1 秒あたりの入力のサンプル数
pub fn align(
    input: impl Iterator<Item = Vec<f32>>,
    ch: usize,
    lead_us: f64,
    rate: f64,
    len: usize,
    mut write: impl FnMut(&[f32]),
) {
    let lead = lead_us / 1e6;
    // 先頭に足す無音(出力のフレーム数)と、最初の出力が当たる入力の位置
    let pad = (lead * RATE).ceil().max(0.0) as usize;
    let pos = (pad as f64 / RATE - lead) * rate;
    let mut skip = pos.floor() as usize;
    let mut rs = Resampler::adaptive(ch);
    rs.set_adjust(rate / RATE);
    rs.start_at(pos - skip as f64);

    let mut written = 0usize;
    let mut emit = |buf: &[f32], written: &mut usize| {
        let n = (buf.len() / ch).min(len - *written);
        if n > 0 {
            write(&buf[..n * ch]);
            *written += n;
        }
    };
    let silence = vec![0f32; BLOCK * ch];
    let mut left = pad.min(len);
    while left > 0 {
        let n = left.min(BLOCK);
        emit(&silence[..n * ch], &mut written);
        left -= n;
    }
    let mut out = Vec::with_capacity(BLOCK * ch * 2);
    // 終わりに無音を少し足して、リサンプラーに残った分も出す
    for mut block in input.chain(std::iter::once(vec![0f32; 4 * ch])) {
        if written >= len {
            break;
        }
        if skip > 0 {
            let n = skip.min(block.len() / ch);
            block.drain(..n * ch);
            skip -= n;
        }
        out.clear();
        rs.process(&block, &mut out);
        emit(&out, &mut written);
    }
    // 長さをそろえる
    while written < len {
        let n = (len - written).min(BLOCK);
        emit(&silence[..n * ch], &mut written);
    }
}

/// 書き出す映像のフレームレート
const VIDEO_FPS: u32 = 30;

/// 映像をそろえる. FFmpeg でタイムスタンプの伸縮・30fps への変換・先頭の黒・末尾の延長をして I420(Y4M)で受け取り、
/// OpenH264 で符号化して、もう 1 つの FFmpeg で MKV に包む. LGPL の FFmpeg は H.264 の符号化器(GPL の x264)を持たないため
fn export_video(t: &Track, t0: f64, total_s: f64, out_dir: &Path, chapters: Option<&Path>) -> Result<()> {
    let ff = tsumami_deps::ffmpeg().context("FFmpeg がないので映像はそろえられません")?;
    let lead = (t.start_us - t0) / 1e6;
    // 自分の時計の 1 秒が、共通時刻では rate 秒. 一定のフレームレートにしてから、先頭を黒で、末尾を最後のフレームで埋める
    let filter = format!(
        "setpts=(PTS-STARTPTS)*{:.9},fps={VIDEO_FPS},tpad=start_duration={lead:.6}:start_mode=add:color=black:stop_duration={total_s:.3}:stop_mode=clone,scale=trunc(iw/2)*2:trunc(ih/2)*2,format=yuv420p",
        t.rate
    );
    let out = out_dir.join(&t.out);
    let mut dec = Command::new(&ff)
        .args(["-hide_banner", "-loglevel", "error", "-i"])
        .arg(&t.path)
        .args(["-vf", &filter, "-t", &format!("{total_s:.6}"), "-f", "yuv4mpegpipe", "pipe:1"])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .spawn()
        .context("FFmpeg を起動できません")?;
    let mut mux = mux_h264(&ff, &out, chapters)?;
    let r = encode_y4m(
        dec.stdout.take().context("FFmpeg の出力がありません")?,
        mux.stdin.take().context("FFmpeg の入力がありません")?,
    );
    if r.is_err() {
        let _ = dec.kill();
    }
    let (ds, ms) = (dec.wait()?, mux.wait()?);
    let frames = r?;
    if !ds.success() || !ms.success() {
        bail!("FFmpeg が失敗しました({ds} / {ms})");
    }
    tracing::info!("映像をそろえました: {}({frames} フレーム)", out.display());
    Ok(())
}

/// 一定のフレームレートの H.264(Annex B)を標準入力で受け取り、MKV に包む FFmpeg.
/// 生の H.264 にはタイムスタンプがないので、フレームの番号から付ける(`setts`). chapters があればチャプターを入れる
fn mux_h264(ff: &Path, out: &Path, chapters: Option<&Path>) -> Result<std::process::Child> {
    let mut cmd = Command::new(ff);
    cmd.args(["-hide_banner", "-loglevel", "error", "-y", "-f", "h264", "-framerate", &VIDEO_FPS.to_string()])
        .args(["-i", "pipe:0"]);
    if let Some(c) = chapters {
        cmd.args(["-f", "ffmetadata", "-i"]).arg(c).args(["-map", "0:v", "-map_chapters", "1"]);
    }
    cmd.args(["-c:v", "copy", "-bsf:v", &format!("setts=ts=N/({VIDEO_FPS}*TB)"), "-f", "matroska"])
        .arg(out)
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .spawn()
        .context("FFmpeg を起動できません")
}

/// Y4M(I420)を読んで H.264(Annex B)にして書く. フレーム数を返す
fn encode_y4m(src: impl std::io::Read, mut dst: impl std::io::Write) -> Result<usize> {
    use std::io::{BufRead, Read};
    let mut r = std::io::BufReader::new(src);
    let mut line = vec![];
    r.read_until(b'\n', &mut line)?;
    let header = String::from_utf8_lossy(&line);
    let mut tokens = header.split_whitespace();
    if tokens.next() != Some("YUV4MPEG2") {
        bail!("Y4M ではありません");
    }
    let (mut w, mut h) = (0usize, 0usize);
    for tok in tokens {
        match tok.split_at(1) {
            ("W", v) => w = v.parse()?,
            ("H", v) => h = v.parse()?,
            ("C", v) if !v.starts_with("420") => bail!("I420 ではありません: {v}"),
            _ => {}
        }
    }
    if w == 0 || h == 0 || w % 2 != 0 || h % 2 != 0 {
        bail!("映像の大きさが不正です: {w}x{h}");
    }
    let mut enc = tsumami_engine::video::H264Encoder::new_for_file(w as u32, h as u32, VIDEO_FPS as f32)?;
    let mut frame = vec![0u8; w * h * 3 / 2];
    let mut n = 0;
    loop {
        line.clear();
        if r.read_until(b'\n', &mut line)? == 0 {
            break;
        }
        if !line.starts_with(b"FRAME") {
            bail!("Y4M のフレームが不正です");
        }
        r.read_exact(&mut frame)?;
        dst.write_all(&enc.encode_i420(&frame)?)?;
        n += 1;
    }
    dst.flush()?;
    Ok(n)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 共通時刻 t(秒)の信号: 440Hz のトーンと、10 秒・50 秒の位置の鋭いパルス
    fn signal(t: f64) -> f32 {
        let tone = (t * 440.0 * std::f64::consts::TAU).sin() * 0.2;
        let pulse: f64 = [10.0, 50.0].iter().map(|c| (-((t - c) / 0.000_1).powi(2)).exp()).sum();
        (tone + pulse) as f32
    }

    /// 共通時刻 start(秒)から、共通時刻の 1 秒あたり rate サンプルで録った secs 秒分
    fn record(start: f64, rate: f64, secs: f64) -> Vec<f32> {
        (0..(secs * rate) as usize).map(|n| signal(start + n as f64 / rate)).collect()
    }

    /// 窓の中の一番大きい値の位置(放物線で小数まで)
    fn peak(x: &[f32], from: usize, to: usize) -> f64 {
        let i = (from..to).max_by(|a, b| x[*a].partial_cmp(&x[*b]).unwrap()).unwrap();
        let (a, b, c) = (x[i - 1] as f64, x[i] as f64, x[i + 1] as f64);
        i as f64 + 0.5 * (a - c) / (a - 2.0 * b + c)
    }

    fn run(x: Vec<f32>, lead_us: f64, rate: f64, len: usize) -> Vec<f32> {
        let mut out = vec![];
        let blocks: Vec<Vec<f32>> = x.chunks(BLOCK).map(|c| c.to_vec()).collect();
        align(blocks.into_iter(), 1, lead_us, rate, len, |b| out.extend_from_slice(b));
        out
    }

    /// 開始が 37ms 遅れ、時計が +300ppm 速い録音を、そろえると 1 サンプル以内で一致する
    #[test]
    fn aligns_offset_and_drift() {
        let rate_b = RATE * (1.0 + 300e-6);
        let a = record(0.0, RATE, 60.0);
        let b = record(0.037, rate_b, 60.0);
        let len = (60.037 * RATE) as usize;
        let ya = run(a, 0.0, RATE, len);
        let yb = run(b, 37_000.0, rate_b, len);
        assert_eq!(ya.len(), len);
        assert_eq!(yb.len(), len);
        for c in [10.0, 50.0] {
            let at = (c * RATE) as usize;
            let (pa, pb) = (peak(&ya, at - 200, at + 200), peak(&yb, at - 200, at + 200));
            assert!((pa - pb).abs() < 1.0, "{c} 秒: {pa} / {pb}");
            assert!((pa - c * RATE).abs() < 1.0, "{c} 秒: {pa}");
        }
        // 先頭は無音
        assert!(yb[..(0.036 * RATE) as usize].iter().all(|v| *v == 0.0));
        // 補正しないと 50 秒の位置で 300ppm 分(約 720 サンプル)ずれる
        let raw = record(0.037, rate_b, 60.0);
        let lead = (0.037 * RATE) as usize;
        let at = (50.0 * RATE) as usize;
        let p = peak(&raw, at - 2000 - lead, at + 2000 - lead) + lead as f64;
        assert!((p - 50.0 * RATE).abs() > 600.0, "{p}");
    }

    /// 開始が t0 より前のファイル(先頭を削る)
    #[test]
    fn 長すぎる収録は書き出さない() {
        assert_eq!(export_len(1_000_000.0, 3_000_000.0).unwrap(), 96_000);
        assert_eq!(export_len(5.0, 1.0).unwrap(), 0);
        assert!(export_len(0.0, 1.7e15).is_err());
        assert!(export_len(f64::NEG_INFINITY, 0.0).is_err());
    }

    #[test]
    fn trims_early_start() {
        let a = record(-0.5, RATE, 20.0);
        let len = (15.0 * RATE) as usize;
        let y = run(a, -500_000.0, RATE, len);
        assert_eq!(y.len(), len);
        let p = peak(&y, (10.0 * RATE) as usize - 200, (10.0 * RATE) as usize + 200);
        assert!((p - 10.0 * RATE).abs() < 1.0, "{p}");
    }

    /// マーカーの時刻を、書き出しの先頭からの秒に換算して書く
    #[test]
    fn writes_markers() {
        let mk = |t: i64, name: &str| Marker {
            id: format!("{t}"),
            time_us: t,
            name: name.into(),
            by: String::new(),
            by_id: String::new(),
        };
        // 書き出しの先頭(t0)は共通時刻 10 秒. 範囲の外(前・後ろ)は除く
        let ms = [mk(12_500_000, "オープニング"), mk(9_000_000, "前"), mk(11_000_000, ""), mk(80_000_000, "後")];
        let rows = marker_rows(&ms, 10_000_000.0, 60.0);
        assert_eq!(rows, vec![(1.0, "印".to_string()), (2.5, "オープニング".to_string())]);
        assert_eq!(audacity_labels(&rows), "1.000000\t1.000000\t印\n2.500000\t2.500000\tオープニング\n");
        let f = ffmetadata(&[(1.0, "a=b;c".into()), (2.5, "x".into())], 60.0);
        assert_eq!(
            f,
            ";FFMETADATA1\n[CHAPTER]\nTIMEBASE=1/1000\nSTART=1000\nEND=2500\ntitle=a\\=b\\;c\n\
             [CHAPTER]\nTIMEBASE=1/1000\nSTART=2500\nEND=60000\ntitle=x\n"
        );
    }

    fn y4m(w: usize, h: usize, frames: usize) -> Vec<u8> {
        let mut v = format!("YUV4MPEG2 W{w} H{h} F30:1 Ip A1:1 C420jpeg\n").into_bytes();
        for f in 0..frames {
            v.extend_from_slice(b"FRAME\n");
            v.extend((0..w * h).map(|i| ((i + f * 9) % 251) as u8));
            v.extend(std::iter::repeat_n(128u8, w * h / 2));
        }
        v
    }

    #[test]
    fn encodes_y4m() {
        let mut out = vec![];
        assert_eq!(encode_y4m(&y4m(64, 48, 3)[..], &mut out).unwrap(), 3);
        assert!(out.starts_with(&[0, 0, 0, 1]));
        assert!(encode_y4m(&b"YUV4MPEG2 W63 H48 C420jpeg\n"[..], &mut vec![]).is_err());
        assert!(encode_y4m(&b"YUV4MPEG2 W64 H48 C444\n"[..], &mut vec![]).is_err());
    }

    /// FFmpeg があれば: 1 秒の映像を、先頭に 0.5 秒の黒を足して 2 秒(30fps で 60 フレーム)に書き出す
    #[test]
    fn exports_video_with_ffmpeg() {
        let Some(ff) = tsumami_deps::ffmpeg() else {
            eprintln!("FFmpeg がないので飛ばします");
            return;
        };
        let dir = std::env::temp_dir().join(format!("tsumami-align-video-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let src = dir.join("in.mkv");
        let mut mux = mux_h264(&ff, &src, None).unwrap();
        encode_y4m(&y4m(160, 120, 30)[..], mux.stdin.take().unwrap()).unwrap();
        assert!(mux.wait().unwrap().success());
        let t = Track { path: src, out: "out.mkv".into(), video: true, start_us: 500_000.0, rate: 1.0, len_us: 0.0 };
        // マーカー 2 つをチャプターにする
        let rows = vec![(0.5, "始まり".to_string()), (1.25, "a=b".to_string())];
        std::fs::write(dir.join("ch.ffmetadata"), ffmetadata(&rows, 2.0)).unwrap();
        export_video(&t, 0.0, 2.0, &dir, Some(&dir.join("ch.ffmetadata"))).unwrap();
        let info = Command::new(&ff).args(["-hide_banner", "-i"]).arg(dir.join("out.mkv")).output().unwrap();
        let info = String::from_utf8_lossy(&info.stderr);
        assert!(info.contains("Chapters:") && info.contains("始まり") && info.contains("a=b"), "{info}");
        assert!(info.contains("start 1.250000"), "{info}");
        let y = Command::new(&ff)
            .args(["-hide_banner", "-loglevel", "error", "-i"])
            .arg(dir.join("out.mkv"))
            .args(["-f", "yuv4mpegpipe", "pipe:1"])
            .output()
            .unwrap();
        assert!(y.status.success());
        let frames = y.stdout.windows(6).filter(|w| w == b"FRAME\n").count();
        assert!((59..=61).contains(&frames), "{frames} フレーム");
        std::fs::remove_dir_all(dir).unwrap();
    }
}
