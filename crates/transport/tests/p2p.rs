//! ランデブーを経由して 2 人が P2P でつながり、メッセージと音声フレームを送り合う.

mod common;

use std::sync::Arc;
use std::time::Duration;

use tsumami_protocol::PeerMsg;
use tsumami_transport::{PeerCmd, PeerEvent, Slot};

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn connect_and_exchange() {
    let _ = tracing_subscriber::fmt().with_env_filter("info").try_init();
    let common::Pair { pa, pb, mut a_rx, mut b_rx } = common::connect_pair(None, None).await;
    pa.send(PeerCmd::Send(PeerMsg::Chat { text: "こんにちは".into() }));

    let mut got_chat = false;
    let mut got_audio = 0;
    // ファイル用の DataChannel: 16KB × 300 個を一気に送り、欠けずに順番どおり届くか
    const CHUNKS: usize = 300;
    let mut got_bin = 0usize;
    let mut got_bin_a = 0usize;
    let mut sent_bin = false;
    let deadline = tokio::time::Instant::now() + Duration::from_secs(20);
    while tokio::time::Instant::now() < deadline
        && !(got_chat && got_audio >= 5 && got_bin == CHUNKS && got_bin_a == CHUNKS)
    {
        tokio::select! {
            Some((_, e)) = a_rx.recv() => match e {
                PeerEvent::Binary(b) => {
                    assert_eq!(u32::from_be_bytes(b[..4].try_into().unwrap()) as usize, got_bin_a, "順番が違います(B→A)");
                    got_bin_a += 1;
                }
                PeerEvent::Error(e) => panic!("A: {e}"),
                _ => {}
            },
            Some((_, e)) = b_rx.recv() => match e {
                PeerEvent::Message(PeerMsg::Chat { text }) => { assert_eq!(text, "こんにちは"); got_chat = true; }
                PeerEvent::Media { slot, data, .. } => { assert_eq!(slot, Slot::Audio(2)); assert_eq!(data[0], 0xFC); got_audio += 1; }
                PeerEvent::Binary(b) => {
                    assert_eq!(b.len(), 16 * 1024);
                    assert_eq!(u32::from_be_bytes(b[..4].try_into().unwrap()) as usize, got_bin, "順番が違います");
                    got_bin += 1;
                }
                PeerEvent::Error(e) => panic!("B: {e}"),
                _ => {}
            },
            _ = tokio::time::sleep(Duration::from_millis(20)) => {
                // Opus の無音フレーム風のデータを、音声の枠 2 で送る
                for i in 0..10u64 {
                    pa.send(PeerCmd::Write { slot: Slot::Audio(2), rtp_time: 960 * (i + 1), data: Arc::from(vec![0xFC, 0xFF, 0xFE]) });
                }
                if !sent_bin {
                    sent_bin = true;
                    for i in 0..CHUNKS as u32 {
                        let mut b = vec![0u8; 16 * 1024];
                        b[..4].copy_from_slice(&i.to_be_bytes());
                        pa.send(PeerCmd::SendBinary(b.clone()));
                        pb.send(PeerCmd::SendBinary(b));
                    }
                }
            }
        }
    }
    assert!(got_chat, "メッセージが届きませんでした");
    assert!(got_audio >= 5, "音声が届きませんでした ({got_audio})");
    assert_eq!(got_bin, CHUNKS, "ファイル用のデータが欠けました");
    assert_eq!(got_bin_a, CHUNKS, "B から A へのデータが欠けました");
    assert_eq!(pa.backlog(), 0);
    assert_eq!(pb.backlog(), 0);
    pa.send(PeerCmd::Close);
    pb.send(PeerCmd::Close);
}
