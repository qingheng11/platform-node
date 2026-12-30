"""Launch an isolated local simulation for browser testing; quit on stdin EOF."""
import contextlib
import os
from pathlib import Path
import subprocess
import sys
import tempfile
from thesis.store import Store

os.umask(0o077)
with tempfile.TemporaryDirectory(prefix="lab-browser-") as folder:
    with contextlib.closing(Store(Path(folder) / "demo-data/lab.sqlite3")) as store:
        store.bootstrap("admin", sys.stdin.readline().strip())
    child = subprocess.Popen(
        [sys.executable, "-B", "-m", "thesis.platform_server", "--demo",
         "--home", folder, "--port", "18879"],
        stdin=subprocess.DEVNULL,
    )
    try:
        sys.stdin.read()
    finally:
        child.terminate()
        try:
            child.wait(timeout=10)
        except subprocess.TimeoutExpired:
            child.kill()
            child.wait()
