import os
import socket, ssl, struct, sys, threading

IP = '45.45.45.46'
T = os.path.expanduser('~/.cache/v2node-proto-test')

def echo(conn):
    try:
        while True:
            d = conn.recv(65536)
            if not d:
                break
            conn.sendall(d)
    except OSError:
        pass
    conn.close()

def source(conn):
    try:
        want = b''
        while len(want) < 8:
            d = conn.recv(8 - len(want))
            if not d:
                return
            want += d
        n = struct.unpack('>Q', want)[0]
        chunk = b'x' * 65536
        while n > 0:
            k = min(n, len(chunk)); conn.sendall(chunk[:k]); n -= k
    except OSError:
        pass
    finally:
        conn.close()

def tls_dest(conn):
    # REALITY target: a TLS 1.3 server answering any server name.
    ctx = ssl.SSLContext(ssl.PROTOCOL_TLS_SERVER)
    ctx.minimum_version = ssl.TLSVersion.TLSv1_3
    ctx.load_cert_chain(T + '/test.crt', T + '/test.key')
    try:
        s = ctx.wrap_socket(conn, server_side=True)
        s.recv(1)
        s.close()
    except (OSError, ssl.SSLError):
        conn.close()

def serve(port, fn):
    s = socket.socket(); s.setsockopt(socket.SOL_SOCKET, socket.SO_REUSEADDR, 1)
    s.bind((IP, port)); s.listen(128)
    while True:
        c, _ = s.accept()
        threading.Thread(target=fn, args=(c,), daemon=True).start()

def udp_echo():
    s = socket.socket(socket.AF_INET, socket.SOCK_DGRAM); s.bind((IP, 31992))
    while True:
        d, a = s.recvfrom(65536); s.sendto(b'echo:' + d, a)

threading.Thread(target=serve, args=(31990, echo), daemon=True).start()
threading.Thread(target=serve, args=(31991, source), daemon=True).start()
threading.Thread(target=serve, args=(31443, tls_dest), daemon=True).start()
udp_echo()
