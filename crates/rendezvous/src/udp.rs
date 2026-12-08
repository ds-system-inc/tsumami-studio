//! UDP ソケットの受信. P2P・WHIP・STUN で共通に使う.

use std::io;
use std::net::SocketAddr;
use std::time::{Duration, Instant};

use tokio::net::UdpSocket;

/// `recv_from` と同じだが、Windows の WSAECONNRESET(os error 10054)を読み飛ばす.
///
/// Windows の UDP ソケットは、送った先から ICMP の「ポート到達不能」が返ると、次の受信が
/// ConnectionReset で失敗する. ICE ではまだ開いていない候補に送るのは普通のことなので、
/// これで受信ループを止めてはいけない.
pub async fn recv_from(socket: &UdpSocket, buf: &mut [u8]) -> io::Result<(usize, SocketAddr)> {
    loop {
        match socket.recv_from(buf).await {
            Err(e) if e.kind() == io::ErrorKind::ConnectionReset => continue,
            r => return r,
        }
    }
}

/// 受信の時刻を OS に記録させる(`recv_from_at` で使う). 対応しない OS では何もしない.
pub fn enable_rx_timestamps(socket: &UdpSocket) {
    #[cfg(unix)]
    unix::enable(socket);
    #[cfg(not(unix))]
    let _ = socket;
}

/// 受信したもの
#[derive(Debug, Clone, Copy)]
pub struct Received {
    pub len: usize,
    pub from: SocketAddr,
    /// パケットがソケットに届いた時刻(OS が記録した時刻. 記録がなければ読んだ時刻)
    pub at: Instant,
    /// 届いてから読むまでの遅れ(OS の記録がなければ None)
    pub lag: Option<Duration>,
}

/// `recv_from` と同じだが、パケットがソケットに届いた時刻も返す.
///
/// 帯域推定(TWCC)は受け手が記録した到着の時刻の間隔から混雑を判断する. 読んだ時刻を使うと、
/// 受け手の CPU が混んで読むのが遅れたぶんが「遅延が増えた」ように見えるので、OS が記録した時刻を使う
/// (`enable_rx_timestamps` を先に呼ぶ. Windows は読んだ時刻).
pub async fn recv_from_at(socket: &UdpSocket, buf: &mut [u8]) -> io::Result<Received> {
    #[cfg(unix)]
    loop {
        match socket.async_io(tokio::io::Interest::READABLE, || unix::recv(socket, buf)).await {
            Err(e) if e.kind() == io::ErrorKind::ConnectionReset => continue,
            r => return r,
        }
    }
    #[cfg(not(unix))]
    {
        let (len, from) = recv_from(socket, buf).await?;
        Ok(Received { len, from, at: Instant::now(), lag: None })
    }
}

/// OS が記録した時刻(壁時計)を `Instant` に直す. 時計が飛んだときなど、おかしな値は使わない
#[cfg_attr(not(unix), allow(dead_code))]
fn arrival(
    now: Instant,
    wall_now: std::time::SystemTime,
    stamped: std::time::SystemTime,
) -> Option<(Instant, Duration)> {
    let lag = wall_now.duration_since(stamped).ok()?;
    if lag > Duration::from_secs(2) {
        return None;
    }
    Some((now.checked_sub(lag)?, lag))
}

#[cfg(unix)]
mod unix {
    use std::io;
    use std::mem::{MaybeUninit, size_of};
    use std::net::{SocketAddr, SocketAddrV4, SocketAddrV6};
    use std::os::fd::AsRawFd;
    use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

    use tokio::net::UdpSocket;

    use super::Received;

    pub fn enable(socket: &UdpSocket) {
        let on: libc::c_int = 1;
        // SO_TIMESTAMP: 受信の時刻(timeval、壁時計)を補助データで受け取る
        let r = unsafe {
            libc::setsockopt(
                socket.as_raw_fd(),
                libc::SOL_SOCKET,
                libc::SO_TIMESTAMP,
                &on as *const _ as *const libc::c_void,
                size_of::<libc::c_int>() as libc::socklen_t,
            )
        };
        if r != 0 {
            tracing::debug!("受信の時刻を記録できません: {}", io::Error::last_os_error());
        }
    }

    pub fn recv(socket: &UdpSocket, buf: &mut [u8]) -> io::Result<Received> {
        let mut addr = MaybeUninit::<libc::sockaddr_storage>::zeroed();
        // 補助データ(timeval 1 つ分より十分大きく、cmsghdr の境界にそろえる)
        let mut control = [0u64; 16];
        let mut iov = libc::iovec { iov_base: buf.as_mut_ptr() as *mut libc::c_void, iov_len: buf.len() };
        let mut msg: libc::msghdr = unsafe { std::mem::zeroed() };
        msg.msg_name = addr.as_mut_ptr() as *mut libc::c_void;
        msg.msg_namelen = size_of::<libc::sockaddr_storage>() as libc::socklen_t;
        msg.msg_iov = &mut iov;
        msg.msg_iovlen = 1;
        msg.msg_control = control.as_mut_ptr() as *mut libc::c_void;
        msg.msg_controllen = size_of::<[u64; 16]>() as _;
        let n = unsafe { libc::recvmsg(socket.as_raw_fd(), &mut msg, 0) };
        if n < 0 {
            return Err(io::Error::last_os_error());
        }
        let now = Instant::now();
        let from = unsafe { to_addr(addr.as_ptr(), msg.msg_namelen) }
            .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "送り元のアドレスが不明です"))?;
        let mut stamped = None;
        unsafe {
            let mut c = libc::CMSG_FIRSTHDR(&msg);
            while !c.is_null() {
                if (*c).cmsg_level == libc::SOL_SOCKET && (*c).cmsg_type == libc::SCM_TIMESTAMP {
                    let tv = std::ptr::read_unaligned(libc::CMSG_DATA(c) as *const libc::timeval);
                    stamped = Some(UNIX_EPOCH + Duration::new(tv.tv_sec as u64, tv.tv_usec as u32 * 1000));
                }
                c = libc::CMSG_NXTHDR(&msg, c);
            }
        }
        let (at, lag) = match stamped.and_then(|s| super::arrival(now, SystemTime::now(), s)) {
            Some((at, lag)) => (at, Some(lag)),
            None => (now, None),
        };
        Ok(Received { len: n as usize, from, at, lag })
    }

    unsafe fn to_addr(a: *const libc::sockaddr_storage, len: libc::socklen_t) -> Option<SocketAddr> {
        unsafe {
            match (*a).ss_family as libc::c_int {
                libc::AF_INET if len as usize >= size_of::<libc::sockaddr_in>() => {
                    let s = &*(a as *const libc::sockaddr_in);
                    let ip = u32::from_be(s.sin_addr.s_addr).into();
                    Some(SocketAddr::V4(SocketAddrV4::new(ip, u16::from_be(s.sin_port))))
                }
                libc::AF_INET6 if len as usize >= size_of::<libc::sockaddr_in6>() => {
                    let s = &*(a as *const libc::sockaddr_in6);
                    let ip = s.sin6_addr.s6_addr.into();
                    Some(SocketAddr::V6(SocketAddrV6::new(
                        ip,
                        u16::from_be(s.sin6_port),
                        s.sin6_flowinfo,
                        s.sin6_scope_id,
                    )))
                }
                _ => None,
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn arrival_from_wall_clock() {
        let now = Instant::now();
        let wall = std::time::SystemTime::now();
        // 30ms 前に届いた
        let (at, lag) = arrival(now, wall, wall - Duration::from_millis(30)).unwrap();
        assert_eq!(lag, Duration::from_millis(30));
        assert_eq!(now - at, Duration::from_millis(30));
        // 未来の時刻・古すぎる時刻(時計が飛んだ)は使わない
        assert!(arrival(now, wall, wall + Duration::from_millis(5)).is_none());
        assert!(arrival(now, wall, wall - Duration::from_secs(10)).is_none());
    }

    #[tokio::test]
    async fn timed_receive() {
        let a = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let b = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        enable_rx_timestamps(&b);
        a.send_to(b"hello", b.local_addr().unwrap()).await.unwrap();
        // 届いてから読むまでに時間をあける
        tokio::time::sleep(Duration::from_millis(50)).await;
        let mut buf = [0u8; 64];
        let r = recv_from_at(&b, &mut buf).await.unwrap();
        assert_eq!(&buf[..r.len], b"hello");
        assert_eq!(r.from, a.local_addr().unwrap());
        if cfg!(unix) {
            // OS の記録は、読んだ時刻より前(送ってから 50ms 待った分)
            let lag = r.lag.expect("受信の時刻");
            assert!(lag >= Duration::from_millis(40), "{lag:?}");
            assert!(r.at + Duration::from_millis(40) <= Instant::now());
        }
    }
}
