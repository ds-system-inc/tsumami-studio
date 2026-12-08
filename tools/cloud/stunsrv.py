# 試験用の STUN 応答(複数のポート). 要求のトランザクション ID の先頭が 1 なら、次のポートのソケットから返す(フィルタリングを調べる)
import selectors, socket, struct, sys
ports = [int(p) for p in sys.argv[1:]]
socks = []
for p in ports:
    s = socket.socket(socket.AF_INET, socket.SOCK_DGRAM); s.bind(('0.0.0.0', p)); socks.append(s)
sel = selectors.DefaultSelector()
for i, s in enumerate(socks): sel.register(s, selectors.EVENT_READ, i)
while True:
    for k, _ in sel.select():
        i = k.data; d, a = socks[i].recvfrom(2000)
        if len(d) < 20: continue
        tid = d[8:20]
        ip = struct.unpack('!I', socket.inet_aton(a[0]))[0] ^ 0x2112A442
        attr = struct.pack('!HHBBHI', 0x0020, 8, 0, 1, a[1] ^ 0x2112, ip)
        resp = struct.pack('!HHI', 0x0101, len(attr), 0x2112A442) + tid + attr
        out = socks[(i + 1) % len(socks)] if tid[0] == 1 else socks[i]
        out.sendto(resp, a)
