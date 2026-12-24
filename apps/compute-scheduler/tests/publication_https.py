#!/usr/bin/env python3
"""Private loopback mTLS publication acceptance; never uses production state."""
import copy
import http.client
import json
import os
from pathlib import Path
import socket
import ssl
import subprocess
import sys
from tempfile import TemporaryDirectory
import time

sys.path.insert(0, str(Path(__file__).resolve().parents[2] / "compute-node/tests"))
from pull_https import make_certificates


def port():
    with socket.socket() as stream:
        stream.bind(("127.0.0.1", 0))
        return stream.getsockname()[1]


def exercise(binary, root):
    make_certificates(root)
    for name in ("publisher", "unapproved"):
        def openssl(*args):
            subprocess.run(["openssl", *args], cwd=root, capture_output=True, check=True)
        openssl("req", "-new", "-newkey", "rsa:2048", "-nodes", "-subj", f"/CN={name}",
                "-keyout", name + "-key.pem", "-out", name + ".csr")
        (root / "client-ext").write_text("extendedKeyUsage=clientAuth\n")
        openssl("x509", "-req", "-in", name + ".csr", "-CA", "ca.pem", "-CAkey", "ca.key",
                "-CAcreateserial", "-days", "1", "-extfile", "client-ext", "-out", name + "-cert.pem")
    state = root / "state"
    state.mkdir(mode=0o700)
    def write(name, value):
        path = root / name
        path.write_text(json.dumps(value))
        path.chmod(0o600)
        return path
    scheduler_config = write("scheduler.json", {"state_dir": str(state), "model_registration": "platform", "remote": {
        "listen": f"127.0.0.1:{port()}", "ca_certificate": str(root / "ca.pem"),
        "certificate": str(root / "server-cert.pem"), "private_key": str(root / "server-key.pem"),
        "nodes": [{"id": "offline-fixture", "certificate": str(root / "client-cert.pem")}],
    }})
    listen = port()
    gateway_config = write("gateway.json", {
        "listen": f"127.0.0.1:{listen}", "state_dir": str(state),
        "ca_certificate": str(root / "ca.pem"), "certificate": str(root / "server-cert.pem"),
        "private_key": str(root / "server-key.pem"), "backend_certificate": str(root / "client-cert.pem"),
        "publisher_certificates": [str(root / "publisher-cert.pem")],
    })
    def request(identity, method, path, value=None, content_type="application/json", raw=None):
        context = ssl.create_default_context(cafile=root / "ca.pem")
        context.set_alpn_protocols(["http/1.1"])
        context.load_cert_chain(root / (identity + "-cert.pem"), root / (identity + "-key.pem"))
        connection = http.client.HTTPSConnection("127.0.0.1", listen, context=context, timeout=8)
        try:
            body = raw if raw is not None else json.dumps(value).encode() if value is not None else None
            connection.request(method, path, body=body, headers={"Content-Type": content_type})
            response = connection.getresponse()
            return response.status, json.loads(response.read())
        finally:
            connection.close()
    def cli(*args):
        return subprocess.check_output([binary, args[0], state, *args[1:]], timeout=8)
    processes = []
    try:
        for args in (("serve", scheduler_config), ("gateway", gateway_config)):
            processes.append(subprocess.Popen([binary, *args], stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL))
        for _ in range(80):
            assert all(process.poll() is None for process in processes)
            try:
                if request("client", "GET", "/healthz")[0] == 200:
                    cli("status", "--json")
                    break
            except (ConnectionRefusedError, subprocess.CalledProcessError):
                time.sleep(0.1)
        else:
            raise AssertionError("private fixture startup timed out")
        route = "/v1/model-releases/fixture-model/variants/fixture-v1"
        digest = "a" * 64
        record = {
            "model_id": "fixture-model", "model_variant_id": "fixture-v1", "display_name": "Fixture-1B",
            "plan": "Fixture-1B-auto", "os": "linux", "architecture": "x86_64",
            "publication_revision": 10,
            "source": {
                "schema_version": 1,
                "model": {"size_bytes": 32, "sha256": digest, "url": "https://artifacts.invalid/model.gguf?fixture-secret"},
                "runtime_files": {"llama-server": {"size_bytes": 32, "sha256": digest, "url": "https://artifacts.invalid/runner?fixture-secret"}},
                "plan": {"schema_version": 1, "model_id": "fixture-model", "variant_id": "fixture-v1",
                         "runtime_id": "runtime", "model_file": "m.gguf", "model_sha256": digest,
                         "runtime_files": {"llama-server": digest}, "context_tokens": 512,
                         "cpu_threads": 4, "gpu_layers": 2, "vram_mib": 512, "memory_mib": 1024},
            },
        }
        assert request("client", "PUT", route, record)[0] == 403
        assert request("publisher", "GET", "/v1/models")[0] == 403
        try:
            request("unapproved", "GET", "/healthz")
        except (ssl.SSLError, http.client.RemoteDisconnected, ConnectionResetError):
            pass
        else:
            raise AssertionError("unapproved certificate reached an endpoint")
        assert request("publisher", "PUT", route, record, content_type="text/plain")[0] == 415
        assert request("publisher", "GET", route)[0] == 405
        wrong = dict(record, model_variant_id="wrong")
        assert request("publisher", "PUT", route, wrong)[0] == 400
        assert request("publisher", "PUT", route, raw=b" " * (480 * 1024 + 1))[0] == 413
        status, reply = request("publisher", "PUT", route, record)
        assert status == 200 and "fixture-secret" not in json.dumps(reply) and "source" not in json.dumps(reply)
        registry = state / "published-models.json"
        before = registry.read_bytes()
        assert request("publisher", "PUT", route, record)[0] == 200 and registry.read_bytes() == before
        public = request("client", "GET", "/v1/models")[1]
        assert public["models"][0]["manifest_present"] and not public["models"][0]["service_available"]
        assert "source" not in public["models"][0] and "fixture-secret" not in json.dumps(public)
        summary = json.loads(cli("model", "show", "Fixture-1B-auto", "--json"))
        assert "source" not in summary and "manifest_origin" not in summary
        assert len(cli("model", "show", "Fixture-1B-auto").splitlines()) <= 10
        show = json.loads(cli("model", "manifest", "Fixture-1B-auto", "--json"))
        assert show["source"]["model"]["url"] == "https://artifacts.invalid/model.gguf"
        assert "fixture-secret" not in cli("model", "manifest", "Fixture-1B-auto").decode()
        invalid = copy.deepcopy(record)
        invalid["publication_revision"] = 11
        invalid["source"]["model"]["sha256"] = "b" * 64
        assert request("publisher", "PUT", route, invalid)[0] == 422 and registry.read_bytes() == before
        disabled = {key: value for key, value in record.items() if key != "source"}
        disabled.update(publication_revision=11, enabled=False)
        assert request("publisher", "PUT", route, disabled)[0] == 200
        assert request("publisher", "PUT", route, record)[0] == 422
        assert not request("client", "GET", "/v1/models")[1]["models"][0]["enabled"]
        saved = registry.read_bytes()
        processes[0].terminate()
        processes[0].wait(timeout=8)
        processes[0] = subprocess.Popen([binary, "serve", scheduler_config], stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
        for _ in range(50):
            try:
                restored = json.loads(cli("model", "show", "Fixture-1B-auto", "--json"))
                if restored["publication_revision"] == 11:
                    break
            except subprocess.CalledProcessError:
                time.sleep(0.1)
        else:
            raise AssertionError("publication did not survive restart")
        assert registry.read_bytes() == saved
        state_value = json.loads(cli("status", "--json"))
        assert state_value["queued"] == state_value["dispatched"] == 0
        # Reopen the existing platform-owned catalog with the new default policy.
        # No model/asset migration or publication re-import should be necessary.
        config = json.loads(scheduler_config.read_text())
        del config["model_registration"]
        scheduler_config.write_text(json.dumps(config))
        processes[0].terminate()
        processes[0].wait(timeout=8)
        processes[0] = subprocess.Popen([binary, "serve", scheduler_config], stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
        for _ in range(80):
            try:
                state_value = json.loads(cli("status", "--json"))
                if state_value["model_registration"] == "manual":
                    break
            except subprocess.CalledProcessError:
                time.sleep(0.1)
        else:
            raise AssertionError("default manual policy did not start")
        assert registry.read_bytes() == saved
        assert request("client", "GET", "/healthz")[1]["model_registration"] == "manual"
        assert request("client", "GET", "/v1/models")[1]["model_registration"] == "manual"
        status, reply = request("publisher", "PUT", route, dict(record, publication_revision=12))
        assert status == 410 and reply["error"]["code"] == "manual_registration_required"
        assert registry.read_bytes() == saved and "fixture-secret" not in json.dumps(reply)

        raw_export = root / "manual-export.private.json"
        export_reply = json.loads(cli("model", "export", "Fixture-1B-auto", str(raw_export), "--json"))
        assert export_reply == {"exported": True, "plan": "Fixture-1B-auto"}
        original_record = json.loads(registry.read_bytes())["models"][0]
        assert json.loads(raw_export.read_text()) == original_record
        assert "fixture-secret" in raw_export.read_text()
        assert raw_export.stat().st_mode & 0o777 == 0o600
        assert raw_export.stat().st_nlink == 1
        before_export = raw_export.read_bytes()
        for name, link in (("ordinary", None), ("soft", "soft"), ("hard", "hard")):
            target = root / (name + ".json")
            if link == "soft":
                target.symlink_to(raw_export)
            elif link == "hard":
                os.link(raw_export, target)
            else:
                target.write_text("keep-existing")
            failed = subprocess.run([binary, "model", str(state), "export", "Fixture-1B-auto", str(target)], capture_output=True, timeout=8)
            assert failed.returncode != 0 and b"fixture-secret" not in failed.stdout + failed.stderr
            if link is None:
                assert target.read_text() == "keep-existing"
        assert raw_export.read_bytes() == before_export
        cli("model", "enable", "Fixture-1B-auto")
        assert request("client", "GET", "/v1/models")[1]["models"][0]["enabled"]
        cli("model", "disable", "Fixture-1B-auto")
        assert not request("client", "GET", "/v1/models")[1]["models"][0]["enabled"]
        cli("model", "enable", "fixture-model", "fixture-v1")
        cli("model", "disable", "fixture-model", "fixture-v1")
        cli("model", "register", str(raw_export))
        assert json.loads(registry.read_bytes())["models"][0] == original_record
        assert state_value["queued"] == state_value["dispatched"] == 0
        return {"real_loopback_mtls": True, "separate_publisher_role": True, "unapproved_certificate_rejected": True,
                "publication_retry_idempotent": True, "invalid_update_atomic": True, "stale_update_rejected": True,
                "private_show_redacted": True, "public_source_hidden": True, "restart_persisted": True,
                "default_manual_preserves_catalog": True, "late_publication_rejected_410": True,
                "exact_private_export_roundtrip": True, "export_refuses_existing_files_and_links": True,
                "manual_enable_disable_cli": True,
                "production_backend_hook_tested": False, "download_or_inference_started": False}
    finally:
        for process in reversed(processes):
            if process.poll() is None:
                process.terminate()
                process.wait(timeout=10)


if __name__ == "__main__":
    os.umask(0o077)
    with TemporaryDirectory(prefix="compute-publication-") as directory:
        print(json.dumps(exercise(Path(sys.argv[1]).resolve(), Path(directory)), indent=2))
