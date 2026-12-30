"""Explicit IPv4 HTTP bindings for a class demo or an SSH tunnel."""
from dataclasses import dataclass
from ipaddress import IPv4Address, IPv4Network
import json
import stat


PRIVATE = tuple(IPv4Network(n) for n in ("10.0.0.0/8", "172.16.0.0/12", "192.168.0.0/16"))


@dataclass(frozen=True)
class HttpNetwork:
    mode: str
    host: str
    port: int
    allow: str = ""

    def __post_init__(self):
        if type(self.port) is not int or not 1024 <= self.port <= 65535:
            raise ValueError("HTTP 端口须为 1024 至 65535 之间的整数。")
        if not isinstance(self.host, str) or not isinstance(self.allow, str):
            raise ValueError("请检查 HTTP 地址与网段。")
        if self.mode == "local":
            if self.host != "127.0.0.1" or self.allow:
                raise ValueError("local 模式只允许 127.0.0.1，无需 allow。")
            return
        if self.mode != "lan" or "/" not in self.allow:
            raise ValueError("局域网模式需指定 lan、内网地址和允许的 IPv4 网段。")
        addr, net = IPv4Address(self.host), IPv4Network(self.allow)
        if (not any(addr in block and net.subnet_of(block) for block in PRIVATE)
                or addr not in net or net.prefixlen < 16
                or net.prefixlen < 31 and addr in (net.network_address, net.broadcast_address)):
            raise ValueError("局域网需使用同一私有子网的主机地址和明确来源范围（/16 或更小的网络）。")

    @property
    def origin(self):
        return f"http://{self.host}:{self.port}"

    @property
    def subnet(self):
        return IPv4Network(self.allow or "127.0.0.1/32")


def read_network(path):
    meta = path.lstat()
    if not stat.S_ISREG(meta.st_mode) or meta.st_mode & 0o022 or meta.st_size > 4096:
        raise ValueError("请使用不允许组和其他人写入的普通网络配置文件。")
    def fields(pairs):
        if len(dict(pairs)) != len(pairs):
            raise ValueError("网络配置中的字段不能重复。")
        return dict(pairs)
    data = json.loads(path.read_text(encoding="utf-8-sig"), object_pairs_hook=fields)
    if type(data) is not dict or set(data) not in ({"mode", "host", "port"}, {"mode", "host", "port", "allow"}):
        raise ValueError("网络配置需要 mode、host、port，局域网模式还需要 allow。")
    return HttpNetwork(**data)
