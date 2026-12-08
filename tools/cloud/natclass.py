# NAT の割り当てとフィルタリングを調べる: natclass.py <IP1> <IP2> <ポート1> <ポート2>(両方の IP で stunsrv.py が動いていること)
import os, socket, struct, sys
ip1, ip2, p1, p2 = sys.argv[1], sys.argv[2], int(sys.argv[3]), int(sys.argv[4])
s = socket.socket(socket.AF_INET, socket.SOCK_DGRAM); s.bind(('0.0.0.0', 0)); s.settimeout(1.5)
def q(addr, alt=False):
    tid = (b'\x01' if alt else b'\x00') + os.urandom(11)
    for _ in range(2):
        s.sendto(struct.pack('!HHI', 1, 0, 0x2112A442) + tid, addr)
        try:
            d, src = s.recvfrom(2000)
        except socket.timeout:
            continue
        port = struct.unpack('!H', d[26:28])[0] ^ 0x2112
        ip = socket.inet_ntoa(struct.pack('!I', struct.unpack('!I', d[28:32])[0] ^ 0x2112A442))
        return f'{ip}:{port}(返事 {src[0]}:{src[1]})'
    return '届かない'
print('ローカル', s.getsockname()[1])
print('フィルタ 別のポートから返す(まだ送っていないポート)', q((ip1, p1), alt=True))
print('割り当て', ip1, p1, q((ip1, p1)))
print('割り当て', ip1, p2, q((ip1, p2)))
print('割り当て', ip2, p1, q((ip2, p1)))
