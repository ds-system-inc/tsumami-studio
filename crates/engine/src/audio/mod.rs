//! 音声エンジン(docs/03-media-engine.md).
//!
//! 10ms ごとに 1 回、次を行う(エンジンのスレッド):
//! 1. 自分のチャネル: 入力(マイク / プレイヤー)→ エコーキャンセル(マイクで on のとき)→ 入力ゲイン → エフェクト → Opus → 送信
//! 2. 相手のチャネル: ジッターバッファ → Opus(欠けたら PLC)→ 送信側との時計のずれを吸収するリサンプラー(playout.rs)
//! 3. すべてのチャネルを、モニターバス(自分が聞く)と配信バスへ、それぞれの音量・パンで混ぜる
//! 4. モニターバスを出力デバイスへ(エコーキャンセルの参照信号にもする). 各チャネルと配信バスは「タップ」で録音・配信に渡す
//!
//! デバイスのクロックとエンジンのずれは、入出力のリングバッファの量で吸収する.

pub mod aec;
pub mod bus;
pub mod effects;
#[cfg(feature = "devices")]
mod engine;
#[cfg(feature = "devices")]
pub mod feed;
#[cfg(feature = "devices")]
pub mod io;
pub mod jitter;
pub mod player;
pub mod playout;
pub mod resample;

#[cfg(feature = "devices")]
pub use engine::*;

/// エンジンのサンプリングレート
pub const RATE: u32 = 48_000;
/// 1 フレーム(10ms)のサンプル数
pub const FRAME: usize = 480;
