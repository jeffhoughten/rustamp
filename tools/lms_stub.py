# A stand-in for Music Assistant's SlimProto server: UDP discovery on 3483,
# the control connection on TCP 3483, and an HTTP server with the audio.
# Framing and field layouts follow what aioslimproto does on the wire.
import socket, struct, sys, threading, time
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer

AUDIO = sys.argv[1]
# What the stub claims the stream carries, as MA's icy-name header would.
ICY_NAME = "Stub Artist - Stub Track"
MODE = sys.argv[2] if len(sys.argv) > 2 else "full"
HTTP_PORT = 8097
log_lock = threading.Lock()
def log(*a):
    with log_lock:
        print("%7.2f" % (time.time() - T0), *a, flush=True)

T0 = time.time()
events = []

# ---- HTTP server with the audio -------------------------------------------
class H(BaseHTTPRequestHandler):
    def log_message(self, *a): pass
    def do_GET(self):
        log("HTTP  <-", self.command, self.path, "| UA:", self.headers.get("User-Agent"))
        body = open(AUDIO, "rb").read()
        self.send_response(200)
        self.send_header("Content-Type", "audio/mpeg")
        # Music Assistant overrides icy-name to the queue item's name on every
        # per-item stream, and that header is the only place a SlimProto player
        # ever sees a track name as text. Captured from MA 2.10.16 as
        # "CHVRCHES - Violent Delights", so the stub sends the same shape.
        self.send_header("icy-name", ICY_NAME)
        self.send_header("Content-Length", str(len(body)))
        self.end_headers()
        self.wfile.write(body)
        log("HTTP  -> sent", len(body), "bytes")

threading.Thread(target=lambda: ThreadingHTTPServer(("0.0.0.0", HTTP_PORT), H).serve_forever(),
                 daemon=True).start()

# ---- UDP discovery ---------------------------------------------------------
def udp():
    s = socket.socket(socket.AF_INET, socket.SOCK_DGRAM)
    s.setsockopt(socket.SOL_SOCKET, socket.SO_REUSEADDR, 1)
    s.bind(("0.0.0.0", 3483))
    while True:
        try:
            data, frm = s.recvfrom(2048)
        except OSError as e:
            log("UDP   <- recv:", e); continue
        if not data.startswith(b"e"):
            log("UDP   <- ignored", data[:8], "from", frm); continue
        # tag(4) len(1) value(len)
        i, asked = 1, []
        while i + 5 <= len(data):
            tag = data[i:i+4]; n = data[i+4]; i += 5 + n
            asked.append(tag.decode())
        log("UDP   <- discovery from", frm, "asking", asked)
        reply = b"E"
        for tag, val in [(b"NAME", b"Music Assistant"), (b"IPAD", b"127.0.0.1"),
                         (b"VERS", b"7.999.999"), (b"UUID", b"stub-0001")]:
            reply += tag + bytes([len(val)]) + val
        try:
            s.sendto(reply, frm)
            log("UDP   -> replied", len(reply), "bytes to", frm)
        except OSError as e:
            log("UDP   -> reply to", frm, "failed:", e)
        events.append("discovery")

threading.Thread(target=udp, daemon=True).start()

# ---- control connection ----------------------------------------------------
def send(sock, opcode, payload=b""):
    sock.sendall(struct.pack("!H", 4 + len(payload)) + opcode + payload)

def strm(command, fmt=b"m", http=b"", port=0, ip=0, replay_gain=0, autostart=b"1"):
    return struct.pack(
        "!cc5sBcBcBBBLHL",
        command, autostart, fmt + b"????", 0, b"0", 0, b"0", 0, 0, 0,
        replay_gain, port, ip,
    ) + http

srv = socket.socket(socket.AF_INET, socket.SOCK_STREAM)
srv.setsockopt(socket.SOL_SOCKET, socket.SO_REUSEADDR, 1)
srv.bind(("0.0.0.0", 3483))
srv.listen(5)
log("waiting for a player on tcp/3483")
conn, peer = srv.accept()
log("TCP   <- player connected from", peer)
events.append("connected")

stats = {}
def reader():
    buf = b""
    while True:
        try:
            chunk = conn.recv(8192)
        except OSError:
            return
        if not chunk:
            log("TCP   <- player closed"); return
        buf += chunk
        while len(buf) >= 8:
            opcode, n = buf[:4], struct.unpack("!I", buf[4:8])[0]
            if len(buf) < 8 + n:
                break
            payload, buf = buf[8:8+n], buf[8+n:]
            if opcode == b"HELO":
                dev, rev, mac = payload[0], payload[1], payload[2:8]
                caps = payload[36:].decode(errors="replace")
                log("TCP   <- HELO dev_id=%d rev=%d mac=%s" %
                    (dev, rev, ":".join("%02x" % b for b in mac)))
                log("         caps:", caps)
                events.append(("helo", dev, caps))
            elif opcode == b"STAT":
                ev = payload[:4].decode(errors="replace")
                f = struct.unpack("!BBBLLLLHLLLLHLL", payload[4:51])
                (_, _, _, bufsize, buffull, rxhi, rxlo, _sig, jif,
                 outsize, outfull, elap_s, _v, elap_ms, ts) = f
                stats[ev] = stats.get(ev, 0) + 1
                if ev != "STMt" or MODE == "backpressure" or stats[ev] <= 2 or stats[ev] % 5 == 0:
                    log("TCP   <- STAT %s  elapsed=%sms buf=%s rx=%s out=%s jiffies=%s ts=%s"
                        % (ev, elap_ms, buffull, (rxhi << 32) | rxlo, outfull, jif, ts))
                if ev == "STMt" and ts:
                    log("TCP   <- STAT STMt echoing the requested timestamp 0x%X" % ts)
                    events.append(("stat", "STMt-echo", ts))
                if ev not in ("STMt",):
                    events.append(("stat", ev, elap_ms))
            elif opcode == b"RESP":
                log("TCP   <- RESP:", payload.decode(errors="replace").strip().replace("\r\n", " | "))
                events.append("resp")
            else:
                log("TCP   <- %s %r" % (opcode.decode(errors='replace'), payload[:40]))

threading.Thread(target=reader, daemon=True).start()

# What Music Assistant sends right after a HELO.
send(conn, b"vers", b"7.9")
send(conn, b"setd", bytes([0xFE]))
send(conn, b"setd", bytes([0]))
send(conn, b"aude", bytes([1, 1]))
send(conn, b"audg", struct.pack("!LLBBLL", 0, 0, 1, 255, 65536, 65536))
log("TCP   -> vers, setd x2, aude, audg(unity)")

ip = struct.unpack("!L", socket.inet_aton("127.0.0.1"))[0]
req = b"GET /test.mp3 HTTP/1.0\r\nHost: 127.0.0.1:%d\r\n\r\n" % HTTP_PORT

time.sleep(1.0)
log("TCP   -> strm 's' (start, mp3, 127.0.0.1:%d)" % HTTP_PORT)
send(conn, b"strm", strm(b"s", b"m", req, HTTP_PORT, ip))

if MODE == "full":
    time.sleep(6)
    log("TCP   -> strm 't' (status request, timestamp 0xCAFE)")
    send(conn, b"strm", strm(b"t", replay_gain=0xCAFE))
    time.sleep(1)
    log("TCP   -> strm 'p' (pause)")
    send(conn, b"strm", strm(b"p"))
    time.sleep(4)
    log("TCP   -> strm 'u' (unpause)")
    send(conn, b"strm", strm(b"u"))
    time.sleep(5)
    log("TCP   -> audg at half gain")
    send(conn, b"audg", struct.pack("!LLBBLL", 0, 0, 1, 255, 32768, 32768))
    time.sleep(4)
    log("TCP   -> strm 'q' (stop)")
    send(conn, b"strm", strm(b"q"))
    time.sleep(2)
elif MODE == "toend":
    # Say nothing and let the track finish on its own, which is the STMu path.
    for _ in range(40):
        time.sleep(1)
        if any(isinstance(e, tuple) and e[0] == "stat" and e[1] == "STMu" for e in events):
            log("the track ended on its own"); break
    time.sleep(2)
elif MODE == "backpressure":
    # A file well over the player's high-water mark: `rx` should climb in
    # steps as the player drains rather than arriving in one go.
    time.sleep(25)
    send(conn, b"strm", strm(b"q"))
    time.sleep(1)

log("---- summary ----")
log("STAT counts:", stats)
log("unique events:", [e for e in events if not (isinstance(e, tuple) and e[0] == "stat")])
log("stat sequence:", [(e[1], e[2]) for e in events if isinstance(e, tuple) and e[0] == "stat"])
conn.close()
