"""Two loopback Agent connections with an isolated database and disposable identities."""
import http.client
import json
from pathlib import Path
import runpy
import secrets
import socket
import sqlite3
import subprocess
import sys
import tempfile
import time
from contextlib import ExitStack

WebSocket = runpy.run_path(str(Path(__file__).with_name("security-smoke.py")))["WebSocket"]


def report(ws, cpu, count):
    ws.send({"method": "report", "params": {"boot_id": "test-boot", "cpu": cpu,
                                            "net_rx_total": count, "net_tx_total": count}})


def exercise(binary):
    with tempfile.TemporaryDirectory() as tmp, ExitStack() as stack:
        db = Path(tmp) / "monitor.db"
        with socket.socket() as sock:
            sock.bind(("127.0.0.1", 0))
            port = sock.getsockname()[1]
        proc = subprocess.Popen([binary, "--listen", f"127.0.0.1:{port}", "--db", str(db)],
                                cwd=tmp, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
        stack.callback(proc.wait, 10)
        stack.callback(proc.terminate)

        def read(path):
            conn = http.client.HTTPConnection("127.0.0.1", port, timeout=3)
            try:
                conn.request("GET", path)
                res = conn.getresponse()
                assert res.status == 200
                return json.load(res)
            finally:
                conn.close()

        for _ in range(100):
            try:
                if read("/healthz")["status"] == "ok":
                    break
            except OSError:
                pass
            time.sleep(.1)
        else:
            raise RuntimeError("test Hub did not start")

        agents = []
        for node in (1, 2):
            token = secrets.token_hex(32)
            with sqlite3.connect(db) as conn:
                conn.execute("INSERT INTO node(id,name,token,created_at) VALUES(?,?,?,0)", (node, f"test-{node}", token))
                conn.execute("INSERT INTO traffic(node_id) VALUES(?)", (node,))
            ws = WebSocket(port, "/api/agent/ws", token=token)
            stack.callback(ws.close)
            ws.receive()  # initial probe assignments
            agents.append(ws)
        report(agents[0], 1, 0)
        report(agents[1], 2, 10)
        for i in range(1, 65):
            report(agents[0], 1, i)
        time.sleep(1.1)
        before = {n["id"]: n["last_seen"] for n in read("/api/nodes")["nodes"]}
        assert min(before.values()) > 0
        time.sleep(1.05)
        report(agents[1], 3, 35)
        for _ in range(40):
            nodes = {n["id"]: n for n in read("/api/nodes")["nodes"]}
            with sqlite3.connect(db) as conn:
                totals = dict(conn.execute("SELECT node_id,total_rx FROM traffic"))
            if totals == {1: 64, 2: 25} and nodes[2]["last_seen"] > before[2] and nodes[2]["metrics"]["cpu"] == 3:
                print("Both nodes online; last cumulative report persisted and independent node advanced")
                return
            time.sleep(.1)
        raise AssertionError("reports did not progress independently")


if __name__ == "__main__":
    exercise(str(Path(sys.argv[1]).resolve()))

