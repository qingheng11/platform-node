#!/usr/bin/env python3
"""Disk-only CLI acceptance. Run on Linux: python3 pull_https.py /path/to/compute-node."""
import copy
import hashlib
import io
import json
import os
from collections import Counter
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from pathlib import Path
import ssl
import subprocess
import sys
import tarfile
import zipfile
from tempfile import TemporaryDirectory
from threading import Event, Thread


def private_file(path, data):
    path.write_bytes(data)
    path.chmod(0o600)


def make_certificates(root):
    def openssl(*args):
        subprocess.run(["openssl", *args], cwd=root, check=True, capture_output=True)

    openssl("req", "-x509", "-newkey", "rsa:2048", "-nodes", "-days", "1",
            "-subj", "/CN=read-only-artifacts-test", "-keyout", "ca.key", "-out", "ca.pem")
    for name, usage in [("server", "serverAuth"), ("client", "clientAuth")]:
        openssl("req", "-new", "-newkey", "rsa:2048", "-nodes", "-subj", f"/CN={name}",
                "-keyout", f"{name}-key.pem", "-out", f"{name}.csr")
        extensions = f"extendedKeyUsage={usage}\n"
        if name == "server":
            extensions += "subjectAltName=IP:127.0.0.1\n"
        (root / "ext").write_text(extensions)
        openssl("x509", "-req", "-in", f"{name}.csr", "-CA", "ca.pem", "-CAkey", "ca.key",
                "-CAcreateserial", "-days", "1", "-extfile", "ext", "-out", f"{name}-cert.pem")


class Server(BaseHTTPRequestHandler):
    def log_message(self, *_args):
        pass

    def do_GET(self):
        assert self.connection.getpeercert()
        name = self.path.split("?")[0].lstrip("/")
        self.server.reads[name] += 1
        if name == "model":
            self.server.started.set()
            assert self.server.release.wait(15)
        body = self.server.files.get(name)
        if body is None:
            self.send_error(404)
            return
        self.send_response(200)
        self.send_header("Content-Length", str(len(body)))
        self.end_headers()
        self.wfile.write(body)


class TicketStore(Server):
    def do_GET(self):
        assert not self.connection.getpeercert()
        assert "Authorization" not in self.headers
        name = self.path.split("?")[0].lstrip("/")
        self.server.reads[name] += 1
        if name == "expired":
            self.send_error(403)
        elif name in self.server.files:
            body = self.server.files[name]
            self.send_response(200)
            self.send_header("Content-Length", str(len(body)))
            self.end_headers()
            self.wfile.write(body)
        else:
            self.send_error(404)


def exercise_runtime_ticket(root, binary):
    with ThreadingHTTPServer(("127.0.0.1", 0), TicketStore) as server:
        server.reads = Counter()
        server.files = {"gguf": b"GGUFticket-model"}
        runtime_files = {"llama-server": b"\x7fELFticket_srv", "llama-fit-params": b"\x7fELFticket_fit"}
        archive = io.BytesIO()
        with zipfile.ZipFile(archive, "w", zipfile.ZIP_DEFLATED) as package:
            for name, body in runtime_files.items():
                package.writestr(name, body)
        server.files["fresh"] = archive.getvalue()
        context = ssl.SSLContext(ssl.PROTOCOL_TLS_SERVER)
        context.load_cert_chain(root / "server-cert.pem", root / "server-key.pem")
        server.socket = context.wrap_socket(server.socket, server_side=True)
        Thread(target=server.serve_forever, daemon=True).start()

        def pin(body):
            return {"size_bytes": len(body), "sha256": hashlib.sha256(body).hexdigest()}

        data = root / "ticket-data"
        env = {**os.environ, "HOME": str(root), "XDG_CONFIG_HOME": str(root / "ticket-config"),
               "XDG_DATA_HOME": str(root / "ticket-xdg"), "COMPUTE_NODE_DATA_DIR": str(data),
               "SSL_CERT_FILE": str(root / "ca.pem"), "CUDA_VISIBLE_DEVICES": ""}

        def call(*args):
            result = subprocess.run([binary, *args, "--json"], env=env, capture_output=True, timeout=30)
            assert b"fixture-secret" not in result.stdout + result.stderr
            assert result.returncode == 0, result.stderr
            return json.loads(result.stdout)

        try:
            call("init")
            received = data / "received-model-sources"
            received.mkdir(mode=0o700)
            source = received / "ticket.json"
            origin = f"https://127.0.0.1:{server.server_port}"
            model_pin = pin(server.files["gguf"])
            archive_pin = pin(server.files["fresh"])
            recipe = {
                "schema_version": 1,
                "ticketed_archive": "runtime",
                "plan": {
                    "schema_version": 1, "model_id": "fixture", "variant_id": "q8",
                    "runtime_id": "ticket-runtime", "model_file": "ticket.gguf",
                    "model_sha256": model_pin["sha256"], "context_tokens": 512,
                    "gpu_layers": 1, "cpu_threads": 1, "resource_mode": "auto",
                    "runtime_files": {name: pin(body)["sha256"] for name, body in runtime_files.items()},
                },
                "model": {**model_pin, "url": f"{origin}/gguf"},
                "archives": {"runtime": {**archive_pin, "format": "zip"}},
                "runtime_files": {name: {**pin(body), "archive": "runtime", "member": name}
                                  for name, body in runtime_files.items()},
            }

            def publish():
                private_file(source, json.dumps(recipe).encode())

            def pull_received():
                return call("pull-received", "ticket")

            asking = {"plan": "ticket", "status": "runtime_ticket_required"}
            publish()
            assert pull_received() == asking and not server.reads
            recipe["archives"]["runtime"]["url"] = f"{origin}/expired?fixture-secret"
            publish()
            assert pull_received() == asking and list(server.reads) == ["expired"]
            assert not (data / "model-plans/ticket.json").exists()
            recipe["archives"]["runtime"]["url"] = f"{origin}/fresh?fixture-secret"
            publish()
            assert pull_received()["downloaded_bytes"] == model_pin["size_bytes"] + archive_pin["size_bytes"]
            assert list(server.reads) == ["expired", "fresh", "gguf"]
            assert call("plan", "validate", "ticket")["verified"]
            recipe["archives"]["runtime"].pop("url")
            publish()
            (data / "Content/Environments/ticket-runtime/llama-server").unlink()
            before = server.reads.copy()
            assert pull_received()["downloaded_bytes"] == 0 and server.reads == before
        finally:
            server.shutdown()
    print("PASS ticketless wait, expired archive renewal before GGUF, cache reuse without ticket")


def exercise(root, binary, server):
    root.chmod(0o700)
    data = root / "data"
    env = {**os.environ, "HOME": str(root), "XDG_CONFIG_HOME": str(root / "cfg"),
           "XDG_DATA_HOME": str(root / "xdg"), "COMPUTE_NODE_DATA_DIR": str(data),
           "CUDA_VISIBLE_DEVICES": "", "PATH": "/nonexistent"}
    def start(*args):
        return subprocess.Popen([binary, *args], env=env, stderr=subprocess.PIPE, stdout=subprocess.PIPE)

    def result(p, ok=True):
        stdout, stderr = p.communicate(timeout=20)
        assert "fixture-secret" not in (stdout + stderr).decode()
        assert (p.returncode == 0) == ok, (p.returncode, stdout, stderr)
        if ok:
            return json.loads(stdout)

    result(start("init", "--json"))
    assert result(start("plan", "list", "--json")) == {"plan_assets": {}}
    result(start("pull", "missing", "--json"), ok=False)
    result(start("pull", "../escape", "--json"), ok=False)
    tls = data / "artifact-tls"
    tls.mkdir(mode=0o700)
    for file in ["ca.pem", "client-key.pem", "client-cert.pem"]:
        private_file(tls / file, (root / file).read_bytes())
    source_dir = data / "model-sources"
    source_dir.mkdir(mode=0o700)
    origin = f"https://127.0.0.1:{server.server_port}"
    files = server.files
    def source(name):
        return {"size_bytes": len(files[name]), "sha256": hashlib.sha256(files[name]).hexdigest(),
                "url": f"{origin}/{name}?fixture-secret"}
    runtime = {name: source(name) for name in files if name != "model"}
    plan = {"schema_version": 1, "model_id": "fixture", "variant_id": "q8", "runtime_id": "fixture-v1",
            "model_file": "tiny.gguf", "model_sha256": source("model")["sha256"],
            "runtime_files": {name: row["sha256"] for name, row in runtime.items()},
            "context_tokens": 512, "gpu_layers": 1, "cpu_threads": 1, "resource_mode": "auto"}
    recipe = {"schema_version": 1, "plan": plan, "mtls_origin": origin,
              "model": source("model"), "runtime_files": runtime}
    recipe_path = source_dir / "fixture.json"
    def save(value):
        private_file(recipe_path, json.dumps(value).encode())

    def pull(ok=True):
        return result(start("pull", "fixture", "--json"), ok)

    save(recipe)
    model = data / "Content/Models/tiny.gguf"
    environment = data / "Content/Environments/fixture-v1"
    published = data / "model-plans/fixture.json"
    # Concurrent process requests are serialized, with no visible plan or model
    # while the first response is held. Only one copy of each file is downloaded.
    first = start("pull", "fixture", "--json")
    assert server.started.wait(8)
    second = start("pull", "fixture", "--json")
    assert not published.exists() and not model.exists()
    server.release.set()
    total_bytes = sum(map(len, files.values()))
    assert result(first) == {"plan": "fixture", "status": "ready",
                             "downloaded_bytes": total_bytes, "reused_bytes": 0}
    assert result(second)["reused_bytes"] == total_bytes
    assert server.reads == {name: 1 for name in files}
    assert result(start("plan", "validate", "fixture", "--json"))["verified"]
    assert (environment / "llama-server").stat().st_mode & 0o100
    assert (environment / "llama-fit-params").stat().st_mode & 0o100
    assert not (data / "runtime.json").exists()
    assert not (data / "run/control.sock").exists()
    # A fully verified legacy install does not need network or TLS credentials.
    (tls / "client-key.pem").rename(tls / "offline-key")
    assert pull()["downloaded_bytes"] == 0
    (tls / "offline-key").rename(tls / "client-key.pem")
    assert server.reads == {name: 1 for name in files}
    # A byte-for-byte pinned partial runtime is completed without refetching GGUF.
    (environment / "libfixture.so").unlink()
    assert pull()["downloaded_bytes"] == len(files["libfixture.so"])
    assert server.reads["model"] == 1
    baseline = published.read_bytes()
    # Both a mutated live model and an incompatible plan are rejected in place.
    original = model.read_bytes()
    private_file(model, original[:-1] + b"X")
    pull(ok=False)
    assert model.read_bytes() != original and published.read_bytes() == baseline
    private_file(model, original)
    conflict = copy.deepcopy(recipe)
    conflict["plan"]["gpu_layers"] = 2
    save(conflict)
    pull(ok=False)
    assert published.read_bytes() == baseline
    # A different plan cannot add files to the immutable environment of an installed plan.
    conflict = copy.deepcopy(recipe)
    conflict["runtime_files"]["extra"] = dict(source("libfixture.so"))
    conflict["plan"]["runtime_files"]["extra"] = conflict["runtime_files"]["extra"]["sha256"]
    private_file(source_dir / "other.json", json.dumps(conflict).encode())
    result(start("pull", "other", "--json"), ok=False)
    assert not (environment / "extra").exists() and not (data / "model-plans/other.json").exists()
    # Cross-origin mTLS URLs are refused before any request, even on a cache hit.
    before = server.reads.copy()
    escape = copy.deepcopy(recipe)
    escape["model"]["url"] = "https://other.invalid/model?fixture-secret"
    save(escape)
    pull(ok=False)
    assert server.reads == before
    # Cached symlinks must not be followed. Download failures never become published.
    published.unlink()
    model.rename(root / "real.gguf")
    model.symlink_to(root / "real.gguf")
    save(recipe)
    pull(ok=False)
    assert not published.exists()
    model.unlink()
    files["model"] = original[:-1] + b"Z"
    pull(ok=False)
    assert not model.exists() and not published.exists()
    assert not list((data / "Content/Models").glob(".compute-pull-*.part"))
    del files["model"]
    pull(ok=False)
    assert not model.exists() and not published.exists()
    files["model"] = original
    assert pull()["downloaded_bytes"] == len(original)
    assert result(start("plan", "validate", "fixture", "--json"))["verified"]
    print("PASS mTLS cold pull, concurrent reuse, disk-only, partial repair, collision, scope, symlink, tamper, 404 and retry")

    # Two independently pinned packages; archive paths never choose output paths.
    packed = copy.deepcopy(recipe)
    packed["plan"].update({"model_file": "zipped.gguf", "runtime_id": "zip-runtime"})
    zbuf = io.BytesIO()
    with zipfile.ZipFile(zbuf, "w", zipfile.ZIP_DEFLATED) as z:
        z.writestr("tools/llama-fit-params", files["llama-fit-params"])
        z.writestr("bin/libfixture.so", files["libfixture.so"])
        z.writestr("../ignored.tmp", b"must never be extracted")
    files["runtime.zip"] = zbuf.getvalue()
    tbuf = io.BytesIO()
    with tarfile.open(fileobj=tbuf, mode="w:gz") as tar:
        member = tarfile.TarInfo("bin/llama-server")
        member.size = len(files["llama-server"])
        tar.addfile(member, io.BytesIO(files["llama-server"]))
    files["runner.tar.gz"] = tbuf.getvalue()
    packed["archives"] = {"environment": source("runtime.zip"), "runner": {**source("runner.tar.gz"), "format": "tar.gz"}}
    for name, row in packed["runtime_files"].items():
        del row["url"]
        row.update({"archive": "runner" if name == "llama-server" else "environment",
                    "member": ("tools/" if name == "llama-fit-params" else "bin/") + name})
    received = data / "received-model-sources"
    received.mkdir(mode=0o700)
    private_file(received / "packed.json", json.dumps(packed).encode())
    result(start("pull", "packed", "--json"), ok=False)
    fetched = result(start("pull-received", "packed", "--json"))
    assert fetched["downloaded_bytes"] == len(files["model"]) + len(files["runtime.zip"]) + len(files["runner.tar.gz"])
    assert result(start("plan", "validate", "packed", "--json"))["verified"]
    assert not list(data.rglob("ignored.tmp"))
    env_path = data / "Content/Environments/zip-runtime"
    (env_path / "llama-server").unlink()
    (tls / "client-key.pem").rename(tls / "offline-key")
    before = server.reads.copy()
    assert result(start("pull-received", "packed", "--json"))["downloaded_bytes"] == 0
    assert server.reads == before and (env_path / "llama-server").read_bytes() == files["llama-server"]
    (tls / "offline-key").rename(tls / "client-key.pem")
    bad = copy.deepcopy(packed)
    bad["plan"]["runtime_id"] = "bad-zip"
    bad["plan"]["model_file"] = "retry.gguf"
    bad["runtime_files"]["llama-fit-params"]["sha256"] = "0" * 64
    bad["plan"]["runtime_files"]["llama-fit-params"] = "0" * 64
    private_file(source_dir / "bad.json", json.dumps(bad).encode())
    result(start("pull", "bad", "--json"), ok=False)
    assert not (data / "model-plans/bad.json").exists()
    assert (data / "Content/Models/retry.gguf").read_bytes() == original
    before = server.reads.copy()
    fixed = copy.deepcopy(packed)
    fixed["plan"].update({"runtime_id":"bad-zip", "model_file":"retry.gguf"})
    private_file(source_dir / "bad.json", json.dumps(fixed).encode())
    assert result(start("pull", "bad", "--json"))["downloaded_bytes"] == 0
    assert server.reads == before
    unsafe = copy.deepcopy(packed)
    unsafe["plan"]["runtime_id"] = "unsafe-zip"
    unsafe["runtime_files"]["llama-fit-params"]["member"] = "../ignored.tmp"
    private_file(source_dir / "unsafe.json", json.dumps(unsafe).encode())
    result(start("pull", "unsafe", "--json"), ok=False)
    assert not (data / "model-plans/unsafe.json").exists()
    print("PASS received-only cold ZIP and tar.gz, exact nested members, digest failure, path traversal refusal, offline archive reuse")


def main():
    binary = str(Path(sys.argv[1]).resolve(strict=True))
    with TemporaryDirectory(prefix="node-pull-") as folder:
        root = Path(folder)
        make_certificates(root)
        server = ThreadingHTTPServer(("127.0.0.1", 0), Server)
        server.reads, server.started, server.release = Counter(), Event(), Event()
        server.files = {"model": b"GGUFtest_model", "llama-server": b"\x7fELFfake_srv",
                        "llama-fit-params": b"\x7fELFfake_fit", "libfixture.so": b"fixture_lib"}
        ctx = ssl.SSLContext(ssl.PROTOCOL_TLS_SERVER)
        ctx.load_cert_chain(root / "server-cert.pem", root / "server-key.pem")
        ctx.load_verify_locations(root / "ca.pem")
        ctx.verify_mode = ssl.CERT_REQUIRED
        server.socket = ctx.wrap_socket(server.socket, server_side=True)
        Thread(target=server.serve_forever, daemon=True).start()
        try:
            exercise(root, binary, server)
        finally:
            server.release.set()
            server.shutdown()
            server.server_close()
        exercise_runtime_ticket(root, binary)


if __name__ == "__main__":
    main()
