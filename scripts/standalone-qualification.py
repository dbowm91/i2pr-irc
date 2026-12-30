#!/usr/bin/env python3
"""Local fixture qualification through the real standalone executable."""
import contextlib
import pathlib
import re
import socket
import socketserver
import subprocess
import sys
import tempfile
import threading
import time

HOST = "fixture.i2p"
MARKER = b"PRIVMSG peer :only-once"
TIMEOUT = 45


def wait_for(predicate, description):
    deadline = time.monotonic() + TIMEOUT
    while time.monotonic() < deadline:
        if predicate():
            return
        time.sleep(0.02)
    raise AssertionError(description)


class Bridge(socketserver.ThreadingTCPServer):
    daemon_threads = True

    def __init__(self):
        super().__init__(("127.0.0.1", 0), Peer)
        self.lock = threading.Lock()
        self.sessions = set()
        self.registrations = 0
        self.lines = []
        self.errors = []

    def snapshot(self):
        with self.lock:
            return self.registrations, list(self.lines), list(self.errors)


class Peer(socketserver.StreamRequestHandler):
    def handle(self):
        self.connection.settimeout(120)
        owned = None

        def receive():
            line = self.rfile.readline(65537)
            assert len(line) <= 65536
            return line.rstrip(b"\r\n")

        def send(line):
            self.wfile.write(line + b"\r\n")
            self.wfile.flush()

        try:
            assert receive().startswith(b"HELLO VERSION ")
            send(b"HELLO REPLY RESULT=OK VERSION=3.1")
            request = receive()
            fields = dict(word.split(b"=", 1) for word in request.split()[2:] if b"=" in word)
            if request.startswith(b"SESSION CREATE "):
                assert fields[b"STYLE"] == b"STREAM" and fields[b"DESTINATION"] == b"TRANSIENT"
                owned = fields[b"ID"]
                with self.server.lock:
                    assert owned not in self.server.sessions
                    self.server.sessions.add(owned)
                send(b"SESSION STATUS RESULT=OK ID=" + owned + b" DESTINATION=" + b"Q" * 600)
                assert not receive(), "unexpected session control payload"
            elif request.startswith(b"STREAM CONNECT "):
                with self.server.lock:
                    assert fields[b"ID"] in self.server.sessions
                assert fields[b"DESTINATION"] == HOST.encode()
                send(b"STREAM STATUS RESULT=OK")
                nick = None
                user = False
                cap = False
                registered = False
                while line := receive():
                    with self.server.lock:
                        self.server.lines.append(line)
                    if line.startswith(b"CAP LS"):
                        send(b":srv CAP * LS :")
                    elif line == b"CAP END":
                        cap = True
                    elif line.startswith(b"NICK "):
                        nick = line.split()[1]
                    elif line.startswith(b"USER "):
                        user = True
                    elif line.startswith(b"PING "):
                        send(b"PONG " + line[5:])
                    if nick and user and cap and not registered:
                        send(b":srv 001 " + nick + b" :welcome")
                        registered = True
                        with self.server.lock:
                            self.server.registrations += 1
            else:
                raise AssertionError("unexpected SAM command")
        except (BrokenPipeError, ConnectionResetError):
            pass
        except Exception as exc:
            with self.server.lock:
                self.server.errors.append(type(exc).__name__)
        finally:
            if owned is not None:
                with self.server.lock:
                    self.server.sessions.discard(owned)


def available_port():
    with socket.socket() as probe:
        probe.bind(("127.0.0.1", 0))
        return probe.getsockname()[1]


def command(binary, *args):
    return subprocess.run([str(binary), *map(str, args)], capture_output=True, timeout=40)


@contextlib.contextmanager
def daemon(binary, config):
    proc = subprocess.Popen([str(binary), "--config", str(config), "run"],
                            stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
    try:
        yield proc
    finally:
        if proc.poll() is None:
            proc.terminate()
            try:
                proc.wait(timeout=45)
            except subprocess.TimeoutExpired:
                proc.kill()
                proc.wait(timeout=5)
                raise AssertionError("daemon shutdown timed out") from None
        assert proc.returncode == 0, f"daemon exit {proc.returncode}"


def connect(port, proc):
    deadline = time.monotonic() + TIMEOUT
    while time.monotonic() < deadline:
        assert proc.poll() is None, "daemon stopped before accept"
        try:
            stream = socket.create_connection(("127.0.0.1", port), timeout=1)
            stream.settimeout(TIMEOUT)
            return stream
        except OSError:
            time.sleep(0.03)
    raise AssertionError("local listener unavailable")


def until(stream, needle):
    deadline = time.monotonic() + TIMEOUT
    data = bytearray()
    while (needle not in data or b"\r\n" not in data[data.find(needle):]) and time.monotonic() < deadline:
        chunk = stream.recv(8192)
        assert chunk, "local stream closed before expected response"
        data.extend(chunk)
        assert len(data) <= 262144, "local response exceeded fixture limit"
    assert needle in data and b"\r\n" in data[data.find(needle):], "expected local response missing"
    return bytes(data)


def authenticate(stream, token, profile, nick):
    stream.sendall(b"CAP LS 302\r\nCAP REQ :soju.im/bouncer-networks\r\n"
                   + b"PASS " + profile + b":" + token + b"\r\nNICK " + nick
                   + b"\r\nUSER client 0 * :fixture\r\nCAP END\r\n")
    until(stream, b"001 " + nick)


def main(binary):
    with tempfile.TemporaryDirectory(prefix="i2pr-irc-fixture-") as temp, Bridge() as bridge:
        thread = threading.Thread(target=bridge.serve_forever, daemon=True)
        thread.start()
        try:
            config = pathlib.Path(temp) / "daemon.conf"
            init = command(binary, "init", "--config", config)
            assert init.returncode == 0, "encrypted init failed"
            token = re.search(rb"(?m)^[0-9a-f]{64}$", init.stdout)
            assert token, "one-time token absent"
            token = token.group()
            port = available_port()
            settings = config.read_text().replace("127.0.0.1:7656", f"127.0.0.1:{bridge.server_address[1]}")
            settings = settings.replace("127.0.0.1:6667", f"127.0.0.1:{port}")
            config.write_text(settings)
            status = command(binary, "status", "--config", config)
            assert status.returncode == 0 and token not in status.stdout, "status failed or leaked token"
            with daemon(binary, config) as proc:
                with connect(port, proc) as denied:
                    denied.sendall(b"PASS wrong:invalid\r\nNICK bad\r\nUSER x 0 * :bad\r\n")
                    until(denied, b"464 ")
                with connect(port, proc) as client:
                    authenticate(client, token, b"operator", b"operator")
                    client.sendall(b"BOUNCER ADDNETWORK name=fixture host=fixture.i2p nickname=bot\r\n")
                    network = re.search(rb"Added network (\d+)", until(client, b"Added network "))
                    assert network, "network creation failed"
                    network_id = network.group(1).decode()
                    wait_for(lambda: bridge.snapshot()[0] >= 1, "first SAM/IRC registration failed")
            config.write_text(settings + f"default_network={network_id}\n")
            with daemon(binary, config) as proc:
                wait_for(lambda: bridge.snapshot()[0] >= 2, "durable network did not restore")
                with connect(port, proc) as client:
                    authenticate(client, token, b"laptop", b"bot")
                    client.sendall(MARKER + b"\r\n")
                    wait_for(lambda: MARKER in bridge.snapshot()[1], "upstream message missing")
            with daemon(binary, config) as proc:
                wait_for(lambda: bridge.snapshot()[0] >= 3, "network did not restore after restart")
                with connect(port, proc) as client:
                    authenticate(client, token, b"phone", b"bot")
                    client.sendall(b"PRIVMSG peer :second-message\r\n")
                    wait_for(lambda: b"PRIVMSG peer :second-message" in bridge.snapshot()[1],
                             "restored generation did not carry chat")
            wait_for(lambda: not bridge.sessions, "SAM control sessions not released")
            _, lines, errors = bridge.snapshot()
            assert not errors, f"fixture protocol errors: {errors}"
            assert lines.count(MARKER) == 1, "non-idempotent chat replayed"
            assert all(token not in line for line in lines), "local credential reached upstream"
            print("PASS: encrypted init, local auth/refusal, SAM/IRC exchange, durable restart, no replay, scope cleanup")
        finally:
            bridge.shutdown()
            thread.join(timeout=5)


if __name__ == "__main__":
    main(pathlib.Path(sys.argv[1]).resolve())
