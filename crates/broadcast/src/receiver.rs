//! 動作確認用の WHIP の受け手(str0m). 結合テストと `examples/whip_receiver.rs` で使う.
//!
//! WHIP のオファーを受けてアンサーを返し、届いた音声・映像(H.264 は Annex B)を `sink` に渡す.

use std::time::Instant;

use anyhow::Result;
use str0m::change::SdpOffer;
use str0m::media::MediaKind;
use str0m::net::{Protocol, Receive};
use str0m::{Candidate, Event, Input, Output, RtcConfig};

/// オファーを受けてアンサー(SDP)を返す. 受信は裏のタスクで続ける. 同じマシンで試す前提で、ループバックで受ける
pub async fn serve_peer<F>(offer: &str, mut sink: F) -> Result<String>
where
    F: FnMut(MediaKind, &[u8]) + Send + 'static,
{
    let socket = tokio::net::UdpSocket::bind("127.0.0.1:0").await?;
    let local = socket.local_addr()?;
    let mut rtc = RtcConfig::new().clear_codecs().enable_opus(true, false).enable_h264(true).build(Instant::now());
    rtc.add_local_candidate(Candidate::host(local, "udp")?);
    let answer = rtc.sdp_api().accept_offer(SdpOffer::from_sdp_string(offer)?)?;
    let sdp = answer.to_sdp_string();
    tokio::spawn(async move {
        let mut kinds = std::collections::HashMap::new();
        let mut buf = vec![0u8; 2000];
        loop {
            let timeout = loop {
                match rtc.poll_output() {
                    Ok(Output::Timeout(t)) => break t,
                    Ok(Output::Transmit(t)) => {
                        let _ = socket.send_to(&t.contents, t.destination).await;
                    }
                    Ok(Output::Event(Event::MediaAdded(m))) => {
                        kinds.insert(m.mid, m.kind);
                    }
                    Ok(Output::Event(Event::MediaData(d))) => {
                        if let Some(k) = kinds.get(&d.mid) {
                            sink(*k, &d.data);
                        }
                    }
                    Ok(Output::Event(_)) => {}
                    Err(_) => return,
                }
            };
            let wait = timeout.saturating_duration_since(Instant::now());
            tokio::select! {
                r = socket.recv_from(&mut buf) => {
                    let Ok((n, source)) = r else { return };
                    let Ok(contents) = buf[..n].try_into() else { continue };
                    let _ = rtc.handle_input(Input::Receive(Instant::now(), Receive { proto: Protocol::Udp, source, destination: local, contents }));
                }
                _ = tokio::time::sleep(wait) => { let _ = rtc.handle_input(Input::Timeout(Instant::now())); }
            }
            if !rtc.is_alive() {
                return;
            }
        }
    });
    Ok(sdp)
}
