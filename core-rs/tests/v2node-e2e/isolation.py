"""Local regression tests. Set V2NODE_APP and V2NODE_CORE_RS to absolute binary paths."""
import json
import os
from pathlib import Path
import signal
import socket
import subprocess
import tempfile
import threading
import time
import unittest
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from urllib.parse import parse_qs, urlsplit


def port():
    with socket.socket() as s:
        s.bind(("127.0.0.1", 0))
        return s.getsockname()[1]


class Panel(BaseHTTPRequestHandler):
    def log_message(self, *args):
        pass

    def do_GET(self):
        url = urlsplit(self.path)
        node = int(parse_qs(url.query)["node_id"][0])
        reply = {"config": self.server.nodes[node], "alivelist": {"alive": {}},
                 "user": {"users": [{"id": 1, "uuid": "12345678-1234-4123-8123-123456789abc"}]}}
        body = json.dumps(reply[url.path.split("/")[-1]]).encode()
        users = url.path.endswith("/user")
        unchanged = users and self.headers.get("If-None-Match") == '"users-v1"'
        if unchanged:
            body = b""
        self.send_response(304 if unchanged else 200)
        if users:
            self.send_header("ETag", '"users-v1"')
        self.send_header("Content-Length", str(len(body)))
        self.end_headers()
        self.wfile.write(body)


class Isolation(unittest.TestCase):
    def setUp(self):
        tmp = tempfile.TemporaryDirectory()
        self.addCleanup(tmp.cleanup)
        self.dir = Path(tmp.name)
        self.panel = ThreadingHTTPServer(("127.0.0.1", 0), Panel)
        self.addCleanup(self.panel.server_close)
        self.addCleanup(self.panel.shutdown)
        threading.Thread(target=self.panel.serve_forever, daemon=True).start()
        self.nodes = self.panel.nodes = {
            i: dict(protocol="vless", network="tcp", listen_ip="127.0.0.1",
                    server_port=port(), base_config=dict(push_interval=1, pull_interval=1))
            for i in [1, 2]}
        self.log = self.dir / "output"
        self.host = "http://127.0.0.1:%d" % self.panel.server_port

    def start(self, core=None):
        config = self.dir / "config.json"
        config.write_text(json.dumps({"Nodes": [
            dict(ApiHost=self.host, NodeID=i, ApiKey="local", RetryCount=0) for i in self.nodes]}))
        env = dict(os.environ, TMPDIR=str(self.dir), V2NODE_ACME_DIRECTORY=getattr(self, "directory", "https://127.0.0.1:9/"))
        if core:
            env["V2NODE_CORE_RS"] = str(core)
        with self.log.open("wb") as out:
            self.app = subprocess.Popen([env["V2NODE_APP"], "server", "-c", str(config)],
                                        env=env, stdout=out, stderr=out)
        self.addCleanup(self.stop)

    def stop(self):
        if self.app.poll() is None:
            self.app.terminate()
            self.app.wait(timeout=5)

    def wait(self, predicate, seconds=8):
        end = time.monotonic() + seconds
        while self.app.poll() is None and time.monotonic() < end:
            if predicate():
                return
            time.sleep(.04)
        self.fail(f"status={self.app.poll()}\n{self.log.read_text()}")

    def listening(self, i):
        with socket.socket() as s:
            s.settimeout(.3)
            return s.connect_ex(("127.0.0.1", self.nodes[i]["server_port"])) == 0

    def refused(self, reason):
        self.wait(lambda: reason in self.log.read_text() and self.listening(2))
        self.assertFalse(self.listening(1))
        self.nodes[1] = {k: v for k, v in self.nodes[1].items()
                         if k not in ("flow", "tls", "tls_settings", "routes", "network_settings")}
        self.nodes[1]["network"] = "tcp"
        self.wait(lambda: self.listening(1) and self.listening(2))

    def test_startup(self):
        self.nodes[1].update(flow="xtls-rprx-vision")
        self.start()
        self.refused("vision without TLS")

    def test_panel_change(self):
        self.start()
        self.wait(lambda: self.listening(1) and self.listening(2))
        # A listener restart would drop this connection. Stay below the 4 s handshake timer.
        with socket.create_connection(("127.0.0.1", self.nodes[2]["server_port"])) as live:
            self.nodes[1] = dict(self.nodes[1], flow="xtls-rprx-vision", network="ws", network_settings={"path": "/"})
            self.refused("vision over ws")
            live.settimeout(.15)
            with self.assertRaises(socket.timeout):
                live.recv(1)

    def test_bad_route(self):
        self.nodes[1]["routes"] = [dict(action="block_port", match=["badport"])]
        self.start()
        self.refused("invalid port: badport")

    def cert(self, mode):
        self.nodes[1] = dict(self.nodes[1], tls=1, tls_settings=dict(
            cert_mode=mode, provider="missing-dns", server_name="test.example",
            cert_file=str(self.dir / "test.pem"), key_file=str(self.dir / "test.key")))

    def test_dns_failure(self):
        self.cert("dns")
        self.start()
        self.wait(lambda: self.listening(2) and "missing-dns" in self.log.read_text())
        time.sleep(1.3)
        errors = [line for line in self.log.read_text().splitlines() if "missing-dns" in line]
        self.assertEqual(len(errors), 1, errors)
        self.assertIn("level=error", errors[0])
        self.assertIn("alidns, cloudflare, dnspod, exec, httpreq, tencentcloud", errors[0])
        self.refused("missing-dns")

    def test_remote_cert_change(self):
        self.start()
        self.wait(lambda: self.listening(1) and self.listening(2))
        self.cert("remote")
        self.refused("tls cert or tls key not exist")

    def test_initial_acme_orders_do_not_race(self):
        # HTTP-01 orders share port 80 and can also share an account file.
        with socket.socket() as ca:
            ca.bind(("127.0.0.1", 0))
            ca.listen()
            self.directory = "http://127.0.0.1:%d/directory" % ca.getsockname()[1]
            self.cert("http")
            self.nodes[2] = dict(self.nodes[2], tls=1, tls_settings=self.nodes[1]["tls_settings"])
            self.nodes[3] = dict(protocol="vless", network="tcp", listen_ip="127.0.0.1",
                                 server_port=port(), base_config=dict(push_interval=1, pull_interval=1))
            self.start()
            ca.settimeout(5)
            with ca.accept()[0]:
                self.wait(lambda: self.listening(3))
                ca.settimeout(.4)
                with self.assertRaises(socket.timeout):
                    ca.accept()[0].close()
            ca.settimeout(5)
            ca.accept()[0].close()
            self.wait(lambda: self.log.read_text().count("request cert error") >= 2)

    def test_cached_pair_survives_unsupported_renewal(self):
        self.cert("self")
        self.start()
        self.wait(lambda: self.listening(1) and self.listening(2))
        original = (self.dir / "test.pem").read_bytes()
        self.cert("dns")
        self.wait(lambda: "Start renew cert" in self.log.read_text())
        self.wait(lambda: "new lego error" in self.log.read_text())
        line = next(line for line in self.log.read_text().splitlines() if "new lego error" in line)
        self.assertIn("level=error", line)
        self.assertIn("missing-dns", line)
        self.assertIn("alidns, cloudflare, dnspod, exec, httpreq, tencentcloud", line)
        self.assertEqual(original, (self.dir / "test.pem").read_bytes())
        self.assertTrue(self.listening(1) and self.listening(2))

    def test_zero_interval_cannot_trigger_immediate_core_timeout(self):
        self.nodes[1]["base_config"]["push_interval"] = 0
        self.start()
        self.wait(lambda: self.listening(2))
        time.sleep(.5)
        self.assertIsNone(self.app.poll(), self.log.read_text()[:1000])
        self.assertNotIn("execution timed out", self.log.read_text()[:1000])

    def test_broken_channel(self):
        # Keep the child alive after it closes its end of the channel.
        peer = self.dir / "cx-a-peer"
        peer.write_text("""#!/usr/bin/env python3
import socket, sys
with socket.socket(socket.AF_UNIX) as sock:
    sock.bind(sys.argv[2])
    sock.listen()
    conn, _ = sock.accept()
    conn.recv(1024)
    conn.close()
sys.stdin.read()
""")
        peer.chmod(0o700)
        self.start(peer)
        self.wait(lambda: "Core control channel failed" in self.log.read_text(), seconds=5)
        self.assertEqual(self.app.wait(timeout=15), 2)
        output = self.log.read_text()
        self.assertIn("level=error msg=", output)
        self.assertIn("op=log", output)
        self.assertIn("err=", output)

    def test_stopped_core(self):
        self.start()
        # A listening socket precedes add_users and periodic task startup.
        self.wait(lambda: self.log.read_text().count("Start report node status") >= 2
                  and self.listening(1) and self.listening(2))
        pid = self.app.pid
        child = int(Path(f"/proc/{pid}/task/{pid}/children").read_text())
        os.kill(child, signal.SIGSTOP)
        try:
            # A five-second task deadline must initiate reload while the
            # process stays alive. A truly stuck reload RPC must then exit 2.
            started = time.monotonic()
            self.wait(lambda: "execution timed out, reloading" in self.log.read_text(), 9)
            self.assertGreaterEqual(time.monotonic() - started, 4)
            self.assertIsNone(self.app.poll())
            self.assertNotIn("Core control channel failed", self.log.read_text())
            reloading = time.monotonic()
            self.assertEqual(self.app.wait(timeout=312), 2)
            self.assertGreaterEqual(time.monotonic() - reloading, 299)
            output = self.log.read_text()
            self.assertIn("level=error msg=", output)
            self.assertIn("call timed out after 300s", output)
            self.assertNotIn("call timed out after 5s", output)
            self.assertIn("op=", output)
        finally:
            try:
                os.kill(child, signal.SIGCONT)
            except ProcessLookupError:
                pass


if __name__ == "__main__":
    unittest.main()
