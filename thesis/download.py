"""Bounded, anonymous HTTPS transfers to the lab inbox. No shell or proxy."""
from contextlib import contextmanager
import hashlib
import http.client
import ipaddress
import os
import re
import shutil
import socket
import ssl
import tempfile
from pathlib import Path
from time import monotonic
from urllib.parse import urljoin, urlsplit

from . import setup_lab

SOURCES = {"huggingface.co", "modelscope.cn", "www.modelscope.cn"}
CDN = ("huggingface.co", "hf.co", "xethub.hf.co", "modelscope.cn", "modelscope.net")
LIMIT = 32 * 1024**3
SPACE = 512 * 1024**2
FILENAME = re.compile(r"[a-zA-Z0-9][a-zA-Z0-9_.-]{0,116}\.gguf")
INVALID = "请使用 Hugging Face 或 ModelScope 公开模型的 HTTPS /resolve/ 直链。"


def address(url, initial=True):
    if (not isinstance(url, str) or not url.isascii() or len(url) > 8192
            or any(ord(c) <= 32 or ord(c) == 127 for c in url) or "\\" in url or "#" in url):
        raise ValueError(INVALID)
    try:
        parts = urlsplit(url)
        host = parts.hostname
        valid = (parts.scheme == "https" and host and parts.netloc.lower() in (host, host + ":443")
                 and re.fullmatch(r"[a-z0-9.-]+", host))
    except ValueError:
        raise ValueError(INVALID) from None
    if not valid:
        raise ValueError(INVALID)
    if initial:
        pattern = r"/[\w.-]+/[\w.-]+/resolve/[\w.-]+/(?:[\w.-]+/)*[\w.-]+\.gguf"
        if host != "huggingface.co":
            pattern = "/models" + pattern
        if (host not in SOURCES or parts.query not in ("", "download=true")
                or any(p in (".", "..") for p in parts.path.split("/"))
                or not re.fullmatch(pattern, parts.path)):
            raise ValueError(INVALID)
    elif host not in SOURCES and not any(host.endswith("." + suffix) for suffix in CDN):
        raise ValueError("仓库返回了未支持的下载域名，请使用本地导入。")
    return host, (parts.path or "/") + (("?" + parts.query) if parts.query else "")


def validate(url, filename, sha256):
    address(url)
    if not FILENAME.fullmatch(filename):
        raise ValueError("文件名须以字母或数字开头，使用英文、数字、点、横线或下划线，并以 .gguf 结尾。")
    if not re.fullmatch(r"[a-fA-F0-9]{64}", sha256):
        raise ValueError("请填写模型发布者提供的 64 位 SHA256。")


class PublicHTTPS(http.client.HTTPSConnection):
    def connect(self):
        # Pin the actual TCP destination to a verified public address. Preserve
        # the original DNS name for TLS SNI, certificate validation and Host.
        results = socket.getaddrinfo(self.host, 443, type=socket.SOCK_STREAM)
        if not results or not all(public_ip(row[4][0]) for row in results):
            raise ValueError("下载地址未解析到公网，请使用本地导入。")
        for family, kind, proto, _, endpoint in results[:6]:
            raw = socket.socket(family, kind, proto)
            raw.settimeout(self.timeout)
            try:
                raw.connect(endpoint)
            except OSError:
                raw.close()
                continue
            try:
                self.sock = self._context.wrap_socket(raw, server_hostname=self.host)
            except BaseException:
                raw.close()
                raise
            return
        raise OSError("connection failed")


def public_ip(ip):
    value = ipaddress.ip_address(ip)
    return value.is_global and not (value.is_multicast or value.is_reserved or value.is_unspecified
                                    or getattr(value, "ipv4_mapped", None) or value.is_loopback)


@contextmanager
def remote(url, check):
    for step in range(6):
        check()
        host, target = address(url, initial=step == 0)
        conn = PublicHTTPS(host, timeout=12, context=ssl.create_default_context())
        try:
            conn.request("GET", target, headers={"User-Agent": "InferenceLab/1.0", "Accept-Encoding": "identity"})
            with conn.getresponse() as response:
                if response.status in (301, 302, 303, 307, 308):
                    location = response.getheader("Location")
                    if not location:
                        raise ValueError("下载重定向缺少地址。")
                    url = urljoin(url, location)
                    continue
                if response.status != 200 or response.getheader("Content-Encoding", "identity") != "identity":
                    raise ValueError(f"模型仓库未返回可下载的完整文件（HTTP {response.status}）。")
                yield response
                return
        finally:
            conn.close()
    raise ValueError("下载重定向次数过多。")


def fetch(inbox, url, filename, sha256, progress, cancel, before_publish):
    from .catalog import inspect_gguf
    validate(url, filename, sha256)
    setup_lab.safe_dir(inbox)
    dest = inbox / filename
    if os.path.lexists(dest):
        raise ValueError("导入目录已有同名文件，请更换名称。")
    deadline = monotonic() + 7200

    def check():
        if cancel.is_set():
            raise ValueError("已取消下载。")
        if monotonic() > deadline:
            raise ValueError("下载超过两小时，请重试或使用本地导入。")

    try:
        with remote(url, check) as data, tempfile.TemporaryDirectory(dir=inbox, prefix=".transfer-") as folder:
            header = data.getheader("Content-Length")
            if header is not None and (len(header) > 14 or not header.isdecimal()):
                raise ValueError("文件长度无效。")
            total = int(header) if header is not None else None
            available = min(LIMIT, shutil.disk_usage(inbox).free - SPACE)
            if available < 1 or (total is not None and not 1 <= total <= available):
                raise ValueError("模型超过 32 GiB 或磁盘剩余空间不足。")
            tmp = Path(folder) / "model.part"
            digest, received = hashlib.sha256(), 0
            progress(0, total)
            with tmp.open("xb") as out:
                os.fchmod(out.fileno(), 0o600)
                while True:
                    check()
                    chunk = data.read(512 * 1024)
                    if not chunk:
                        break
                    received += len(chunk)
                    if received > available or received > (total or available):
                        raise ValueError("下载内容超过文件上限或磁盘预算。")
                    out.write(chunk)
                    digest.update(chunk)
                    progress(received, total)
                if not received or (total is not None and received != total):
                    raise ValueError("下载未完成，请重试。")
                out.flush()
                os.fsync(out.fileno())
            if digest.hexdigest() != sha256.lower():
                raise ValueError("SHA256 不匹配，文件未进入导入目录。")
            inspect_gguf(tmp)
            check()
            before_publish()
            setup_lab.publish(tmp, dest)
    except (OSError, http.client.HTTPException):
        raise ValueError("下载未完成，请检查网络、仓库地址、同名文件和磁盘空间。") from None
