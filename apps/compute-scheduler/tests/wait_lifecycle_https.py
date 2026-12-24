#!/usr/bin/env python3
"""Final binary, private loopback mTLS and owner IPC; no real node or model."""

import http.client
import json
import os
from pathlib import Path
import socket
import ssl
import subprocess
import sys
import tempfile
import time
import uuid

sys.path.insert(0, str(Path(__file__).resolve().parents[2] / "compute-node/tests"))
from pull_https import make_certificates


def free_port():
    with socket.socket() as s:
        s.bind(("127.0.0.1", 0))
        return s.getsockname()[1]


def exercise(binary, root):
    make_certificates(root)
    state = root / "state"
    state.mkdir(mode=0o700)
    home = root / "fake-home"
    home.mkdir(mode=0o700)
    data = root / "fake-node"
    data.mkdir(mode=0o700)
    plan = "Fixture-1B-auto"
    config = root / "scheduler.json"
    config.write_text(
        json.dumps(
            {
                "state_dir": str(state),
                "node": {
                    "id": "fake-offline",
                    "binary": "/bin/false",
                    "config_home": str(home),
                    "data_dir": str(data),
                    "plans": [plan],
                },
            }
        )
    )
    listen = free_port()
    gw = root / "gateway.json"
    gw.write_text(
        json.dumps(
            {
                "listen": f"127.0.0.1:{listen}",
                "state_dir": str(state),
                "ca_certificate": str(root / "ca.pem"),
                "certificate": str(root / "server-cert.pem"),
                "private_key": str(root / "server-key.pem"),
                "backend_certificate": str(root / "client-cert.pem"),
            }
        )
    )
    context = ssl.create_default_context(cafile=root / "ca.pem")
    context.set_alpn_protocols(["http/1.1"])
    context.load_cert_chain(root / "client-cert.pem", root / "client-key.pem")
    processes = []

    def cli(*args, prompt=None):
        result = subprocess.run(
            [str(binary), args[0], str(state), *args[1:]],
            input=prompt,
            capture_output=True,
            text=True,
            timeout=12,
        )
        assert result.returncode == 0, "isolated CLI failed"
        return json.loads(result.stdout)

    def get(path):
        c = http.client.HTTPSConnection("127.0.0.1", listen, context=context, timeout=8)
        try:
            c.request("GET", path)
            r = c.getresponse()
            body = json.loads(r.read())
            assert r.status == 200
            return body
        finally:
            c.close()

    def start_scheduler():
        p = subprocess.Popen(
            [str(binary), "serve", str(config)],
            stdout=subprocess.DEVNULL,
            stderr=subprocess.DEVNULL,
        )
        processes.append(p)
        for _ in range(80):
            assert p.poll() is None
            try:
                cli("status", "--json")
                return p
            except (AssertionError, subprocess.SubprocessError):
                time.sleep(0.05)
        raise AssertionError("scheduler startup timeout")

    def stop(p):
        p.terminate()
        p.wait(timeout=12)

    def submit(task):
        return cli(
            "submit-web", plan, "a" * 64, str(task), prompt="Please reply SAFE only."
        )

    try:
        scheduler = start_scheduler()
        gateway = subprocess.Popen(
            [str(binary), "gateway", str(gw)],
            stdout=subprocess.DEVNULL,
            stderr=subprocess.DEVNULL,
        )
        processes.append(gateway)
        for _ in range(80):
            try:
                health = get("/healthz")
                break
            except (OSError, AssertionError):
                time.sleep(0.05)
        else:
            raise AssertionError("gateway startup timeout")
        assert health["model_registration"] == "manual"
        assert health["admission"] == {
            "queued_replay_supported": True,
            "web_queue_timeout_seconds": None,
            "queue_window": 64,
            "task_window": 256,
        }
        task = uuid.uuid4()
        assert submit(task)["state"] == "queued"
        record = state / "web-admissions" / f"{task}.json"
        raw = json.loads(record.read_text())
        assert (
            raw["phase"] == "queued" and "Please reply SAFE" not in record.read_text()
        )
        assert not any(k in raw for k in ["prompt", "ticket", "browser_endpoint_id"])
        stop(scheduler)
        scheduler = start_scheduler()
        restored = get(f"/v1/tasks/{task}")
        assert (
            restored["state"] == "queued"
            and restored["replay_required"] is True
            and restored["execution_state"] == "not_executed"
        )
        assert submit(task)["state"] == "queued"
        assert not get(f"/v1/tasks/{task}").get("replay_required", False)
        cancelled = cli("task", "cancel", str(task), "--json")
        assert cancelled["state"] == "cancelled"
        stop(scheduler)
        scheduler = start_scheduler()
        assert (
            submit(task)["state"] == "cancelled"
            and get(f"/v1/tasks/{task}")["state"] == "cancelled"
        )
        assert "phase" not in json.loads(record.read_text())

        # Synthetic boundary injection in a private fixture: no node has run.
        for kind in ["dispatching", "legacy"]:
            current = uuid.uuid4()
            submit(current)
            marker = state / "web-admissions" / f"{current}.json"
            stop(scheduler)
            entry = json.loads(marker.read_text())
            if kind == "legacy":
                entry.pop("phase")
            else:
                entry["phase"] = "dispatching"
            marker.write_text(json.dumps(entry))
            marker.chmod(0o600)
            scheduler = start_scheduler()
            assert get(f"/v1/tasks/{current}")["state"] == "outcome_unknown"
            assert submit(current)["state"] == "outcome_unknown"
            assert cli("status", "--json")["queued"] == 0

        pending = uuid.uuid4()
        submit(pending)
        stop(scheduler)
        scheduler = start_scheduler()
        assert get(f"/v1/tasks/{pending}")["replay_required"]
        assert cli("task", "cancel", str(pending), "--json")["state"] == "cancelled"
        stop(scheduler)
        scheduler = start_scheduler()
        assert submit(pending)["state"] == "cancelled"
        assert cli("status", "--json")["queued"] == 0
        return {
            "final_binary_loopback_mtls": True,
            "manual_registration_preserved": True,
            "health_admission_contract": True,
            "queued_marker_contains_no_prompt_or_ticket": True,
            "queued_survives_restart_requires_exact_replay": True,
            "owner_ipc_replay_restores_same_task": True,
            "cancel_survives_restart_and_late_replay": True,
            "recovered_queued_cancel_before_replay": True,
            "dispatching_and_legacy_never_replayed": True,
            "real_node_or_gpu_used": False,
            "real_model_download_or_generation": False,
            "production_platform_tested": False,
        }
    finally:
        for p in reversed(processes):
            if p.poll() is None:
                stop(p)


if __name__ == "__main__":
    os.umask(0o077)
    with tempfile.TemporaryDirectory(prefix="compute-web-wait-") as directory:
        result = exercise(Path(sys.argv[1]).resolve(), Path(directory))
    print(json.dumps(result, indent=2))
