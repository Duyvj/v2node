"""Run with PYTHONPATH pointing at shoes/tests/v2node-e2e and the isolation binary variables."""
import os
from pathlib import Path
import signal
import socket
import subprocess
import threading
import time
import unittest
import isolation


class Lifecycle(unittest.TestCase):
    setUp = isolation.Isolation.setUp
    start = isolation.Isolation.start
    wait = isolation.Isolation.wait
    listening = isolation.Isolation.listening
    cert = isolation.Isolation.cert

    def stop(self):
        try:
            isolation.Isolation.stop(self)
        except subprocess.TimeoutExpired:
            self.app.kill()
            self.app.wait()
            raise

    def test_non_acme_cert_retries_without_panel_change(self):
        self.cert("remote")
        self.start()
        self.wait(lambda: self.listening(2) and
                  self.log.read_text().count("tls cert or tls key not exist") >= 2, 4)
        self.assertFalse(self.listening(1))

    def test_periodic_timeout_reloads_and_recovers(self):
        self.start()
        # A listening socket precedes add_users and periodic task startup.
        self.wait(lambda: self.log.read_text().count("Start report node status") >= 2
                  and self.listening(1) and self.listening(2))
        pid = self.app.pid
        child = int(Path(f"/proc/{pid}/task/{pid}/children").read_text())
        os.kill(child, signal.SIGSTOP)
        try:
            self.wait(lambda: "execution timed out, reloading" in self.log.read_text(), 9)
            time.sleep(.4)
            self.assertIsNone(self.app.poll(), self.log.read_text())
        finally:
            os.kill(child, signal.SIGCONT)
        self.wait(lambda: self.log.read_text().count("Added 1 new users") >= 4 and
                  self.listening(1) and self.listening(2))
        self.assertNotIn("Core control channel failed", self.log.read_text())

    def test_reload_cancels_order_and_mutex_wait(self):
        with socket.socket() as ca:
            ca.bind(("127.0.0.1", 0))
            ca.listen()
            ca.settimeout(5)
            self.directory = "http://127.0.0.1:%d/directory" % ca.getsockname()[1]
            healthy = self.nodes[1].copy()
            self.cert("http")
            self.nodes[3] = dict(self.nodes[1], server_port=isolation.port())
            self.start()
            with ca.accept()[0] as held:
                self.wait(lambda: self.listening(2))
                self.nodes[1] = healthy
                self.nodes[3] = dict(healthy, server_port=isolation.port())
                self.nodes[2]["routes"] = [dict(action="block_port", match=["25"])]
                self.wait(lambda: all(self.listening(i) for i in (1, 2, 3)), 4)
                held.settimeout(1)
                while held.recv(4096):
                    pass

    def test_reload_cancels_old_periodic_poll(self):
        blocked, disconnected = threading.Event(), threading.Event()

        class Blocking(isolation.Panel):
            def do_GET(handler):
                if ("/user?" in handler.path and "node_id=1" in handler.path
                        and handler.headers.get("If-None-Match") and not blocked.is_set()):
                    blocked.set()
                    handler.connection.settimeout(7)
                    try:
                        if not handler.connection.recv(1):
                            disconnected.set()
                    except ConnectionResetError:
                        disconnected.set()
                    except socket.timeout:
                        pass
                    return
                super().do_GET()

        self.panel.RequestHandlerClass = Blocking
        self.start()
        self.wait(blocked.is_set)
        self.nodes[2]["routes"] = [dict(action="block_port", match=["25"])]
        self.wait(lambda: "重启成功" in self.log.read_text() and
                  self.listening(1) and self.listening(2), 3)
        self.assertTrue(disconnected.wait(1), "previous monitor still waiting after reload")
        time.sleep(5)
        self.assertEqual(self.log.read_text().count("重启成功"), 1)
        self.assertNotIn("execution timed out, reloading", self.log.read_text())

    def test_term_interrupts_reload_panel_fetch(self):
        blocked, release = threading.Event(), threading.Event()
        class Blocking(isolation.Panel):
            def do_GET(handler):
                if "/config?" in handler.path and "node_id=1" in handler.path and getattr(handler.server,"stall",False):
                    blocked.set()
                    release.wait(15)
                    return
                super().do_GET()
        self.panel.RequestHandlerClass = Blocking
        self.start()
        self.wait(lambda: self.listening(1) and self.listening(2))
        self.panel.stall = True
        self.nodes[2]["routes"] = [dict(action="block_port", match=["25"])]
        try:
            self.wait(lambda: blocked.is_set() and not self.listening(2))
            self.app.terminate()
            self.assertEqual(self.app.wait(1.5), 0)
        finally:
            release.set()


if __name__ == "__main__":
    unittest.main()
