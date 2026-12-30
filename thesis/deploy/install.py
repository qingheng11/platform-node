#!/usr/bin/env python3
"""Ubuntu user services: a direct HTTP application or the original TLS pair."""
import argparse
import contextlib
import ipaddress
import os
from pathlib import Path
import re
import shutil
import socket
import sqlite3
import stat
import subprocess
import sys
import tempfile


ROOT = Path(__file__).resolve().parents[2]
if __package__:
    from ..network import read_network
else:
    sys.path.insert(0, str(ROOT))
    from thesis.network import read_network

TEMPLATE = Path(__file__).with_name("nginx.conf.in")
APP, PROXY = "llm-lab.service", "llm-lab-proxy.service"
HTTP = "llm-lab-http.service"
NETWORKS = tuple(map(ipaddress.IPv4Network, ("10.0.0.0/8", "172.16.0.0/12", "192.168.0.0/16")))
TEMPS = ("logs", "client_temp", "proxy_temp", "fastcgi_temp", "uwsgi_temp", "scgi_temp")


def check(ok, message):
    if not ok:
        raise ValueError(message)


def path_arg(value):
    path = Path(value).expanduser().absolute()
    check(path.is_absolute() and ".." not in path.parts and re.fullmatch(r"[/A-Za-z0-9_.+-]+", str(path)),
          "请使用不含空格和特殊字符的路径。")
    return path


def trusted(path, private=False):
    for item in (path, *path.parents):
        meta = item.lstat()
        sticky = meta.st_uid == 0 and stat.S_ISDIR(meta.st_mode) and meta.st_mode & stat.S_ISVTX
        check(not stat.S_ISLNK(meta.st_mode) and meta.st_uid in (0, os.geteuid())
              and (sticky or not meta.st_mode & 0o022), "路径含链接或可被其他账号改写。")
    if private:
        meta = path.lstat()
        check(meta.st_uid == os.geteuid() and not meta.st_mode & 0o077
              and (path.is_dir() or meta.st_nlink == 1), "请将实验目录设为 0700，私钥设为 0600。")


def render(ip, networks):
    address = ipaddress.IPv4Address(ip)
    allowed = NETWORKS if str(address) != "127.0.0.1" else (ipaddress.IPv4Network("127.0.0.1/32"),)
    check(any(address in n for n in allowed), "只允许明确的内网 IPv4 地址，或仅本机 127.0.0.1。")
    access = []
    for cidr in networks:
        network = ipaddress.IPv4Network(cidr, strict=True)
        check(any(network.subnet_of(n) for n in allowed), "请限定可信的内网 IPv4 网段。")
        access.append(f"        allow {network};")
    check(access, "至少指定一个允许的来源网段。")
    return TEMPLATE.read_text(encoding="utf-8").replace("@IP@", str(address)).replace("@ACCESS@", "\n".join(access))


def run(*args, env=None, stdin=None):
    return subprocess.run([str(arg) for arg in args], check=True, input=stdin, env=env,
                          capture_output=True, timeout=120).stdout


def tls_setup(folder, ip, cert=None, key=None):
    folder.mkdir(mode=0o700)
    leaf, private = folder / "server.crt", folder / "server.key"
    if cert:
        trusted(key, private=True)
        check(cert.is_file() and key.is_file(), "请检查证书及私钥。")
        shutil.copyfile(cert, leaf)
        shutil.copyfile(key, private)
    else:
        # Issue exactly once. Never retain a CA signing key in the deployment.
        ca = folder / "ca.crt"
        with tempfile.TemporaryDirectory(dir=folder) as temp:
            signer, req, ext = (Path(temp) / filename for filename in ("ca.key", "server.csr", "extensions"))
            common = ["-new", "-newkey", "ec", "-pkeyopt", "ec_paramgen_curve:P-256", "-nodes", "-sha256"]
            run("openssl", "req", *common, "-x509", "-days", "366", "-subj", "/CN=LLM Lab Local CA",
                "-keyout", signer, "-out", ca, "-addext", "basicConstraints=critical,CA:TRUE,pathlen:0",
                "-addext", "keyUsage=critical,keyCertSign,cRLSign")
            run("openssl", "req", *common, "-subj", f"/CN={ip}", "-keyout", private, "-out", req)
            ext.write_text(f"subjectAltName=IP:{ip}\nbasicConstraints=critical,CA:FALSE\n"
                           "keyUsage=critical,digitalSignature\nextendedKeyUsage=serverAuth\n")
            run("openssl", "x509", "-req", "-in", req, "-CA", ca, "-CAkey", signer,
                "-set_serial", "1", "-days", "365", "-sha256", "-extfile", ext, "-out", leaf)
        run("openssl", "verify", "-purpose", "sslserver", "-verify_ip", ip, "-CAfile", ca, leaf)
    private.chmod(0o600)


def tls_check(folder, ip):
    leaf, private = folder / "server.crt", folder / "server.key"
    trusted(folder, private=True)
    trusted(private, private=True)
    trusted(leaf)
    run("openssl", "x509", "-in", leaf, "-noout", "-checkend", "0")
    # openssl x509 -checkip merely prints a mismatch on some releases.
    names = run("openssl", "x509", "-in", leaf, "-noout", "-ext", "subjectAltName").decode()
    check(ip in re.findall(r"IP Address:([0-9.]+)", names), "证书未包含目标 IPv4 SAN。")
    check(run("openssl", "x509", "-in", leaf, "-pubkey", "-noout")
          == run("openssl", "pkey", "-in", private, "-passin", "pass:", "-pubout"),
          "证书与私钥不匹配。")


def marker(home):
    return f"# Managed by thesis/deploy for {home}\n"


def units(args, nginx, root):
    prefix = args.home / "proxy"
    python = args.venv / "bin/python" if args.venv else Path("/usr/bin/python3")
    check(python.is_file() and os.access(python, os.X_OK), "请检查 Python 解释器路径。")
    if args.venv:
        trusted(args.venv)
        trusted(python.resolve(strict=True))
    packages = "" if args.venv else f"{root}/vendor"
    config = getattr(args, "network", None)
    binding = f"--network {config}" if config else f"--port 18766 --origin https://{args.ip}:19443"
    app = (f"Environment=PYTHONPATH={packages}\nEnvironment=PYTHONNOUSERSITE=1\n"
           f"ExecStart={python} -B -m thesis.platform_server --home {args.home} "
           + binding + (" --demo" if args.demo else ""))
    proxy = (f"Environment=LD_LIBRARY_PATH={args.lib_dir}\n" if args.lib_dir else "")
    proxy += f"ExecStart={nginx} -p {prefix}/ -c nginx.conf\nKillSignal=SIGQUIT"
    def unit(name, execution, depends=""):
        return marker(args.home) + f"""[Unit]
Description=LLM Lab {name}
{depends}StartLimitIntervalSec=0

[Service]
Type=simple
WorkingDirectory={root}
UMask=0077
NoNewPrivileges=yes
LimitCORE=0
Restart=on-failure
RestartSec=8s
TimeoutStopSec=120s
KillMode=mixed
{execution}

[Install]
WantedBy=default.target
"""
    if config:
        return {HTTP: unit("HTTP", app)}
    return {APP: unit("application", app), PROXY: unit("TLS proxy", proxy, f"Wants={APP}\nAfter={APP}\n")}


def ng_test(args, nginx, prefix):
    env = {"PATH": "/usr/bin:/bin", "LANG": "C.UTF-8"}
    if args.lib_dir:
        env["LD_LIBRARY_PATH"] = str(args.lib_dir)
    run(nginx, "-t", "-p", f"{prefix}/", "-c", "nginx.conf", env=env)


def new_text(path, text):
    with path.open("x", encoding="utf-8") as dest:
        dest.write(text)


def control(*args):
    return run("systemctl", "--user", *args).decode().strip()


def check_units(folder, home, removing=False, names=(APP, PROXY)):
    wants = folder / "default.target.wants"
    if os.path.lexists(wants):
        trusted(wants)
        check(wants.is_dir(), "服务启动目录无效。")
    for unit in names:
        path = folder / unit
        check(not os.path.lexists(folder / f"{unit}.d"), "检测到同名服务的额外配置，已停止。")
        if removing:
            check(path.is_file(), "指定的服务未安装或缺少服务文件。")
            trusted(path, private=True)
            check(path.is_file() and path.read_text().startswith(marker(home))
                  and control("show", unit, "-p", "FragmentPath", "--value") == str(path),
                  "当前服务不属于指定实验，未卸载。")
        else:
            check(not os.path.lexists(path) and not os.path.lexists(folder / "default.target.wants" / unit)
                  and control("show", unit, "-p", "LoadState", "--value") == "not-found",
                  "已存在同名服务，未覆盖。")


def uninstall(home, folder, http=False):
    names = (HTTP,) if http else (PROXY, APP)
    check_units(folder, home, removing=True, names=reversed(names))
    control("disable", "--now", *names)
    for name in names:
        (folder / name).unlink()
    control("daemon-reload")
    print("已移除所选用户服务，保留实验数据与配置。")


def install(args, folder):
    root, home = path_arg(ROOT), args.home
    network = None
    if getattr(args, "network", None):
        check(not any((args.ip, args.allow, args.nginx, args.lib_dir, args.cert, args.key)),
              "--network 只用于 HTTP，不能与代理、证书及 --ip、--allow 混用。")
        trusted(args.network)
        network = read_network(args.network)
    else:
        check(args.ip and args.allow, "HTTP 请提供 --network，HTTPS 请提供 --ip 和 --allow。")
        text = render(args.ip, args.allow)
    check(bool(args.cert) == bool(args.key), "请同时提供 --cert 与 --key。")
    nginx = args.nginx or Path("/usr/sbin/nginx")
    available = nginx.is_file() and os.access(nginx, os.X_OK)
    check(network or available or (args.dry_run and not args.nginx), "请指定可执行的可信 Nginx 程序。")
    if not network and available:
        trusted(nginx)
    if args.lib_dir:
        trusted(args.lib_dir)
        check(args.lib_dir.is_dir(), "私有库目录无效。")
    services = units(args, nginx, root)
    prefix = home / "proxy"
    if not args.dry_run:
        trusted(root)
        trusted(home, private=True)
        check((root / "thesis/platform_server.py").is_file(), "缺少服务入口文件。")
        check((root / "thesis/frontend/dist/index.html").is_file()
              and (root / "thesis/frontend/dist/assets").is_dir(), "请先构建网页。")
        db = home / ("demo-data" if args.demo else "platform-data") / "lab.sqlite3"
        check(db.is_file(), "请先在服务器终端初始化管理员。")
        trusted(db, private=True)
        try:
            with contextlib.closing(sqlite3.connect(db.as_uri() + "?mode=ro", uri=True)) as conn:
                check(conn.execute("SELECT 1 FROM users WHERE enabled=1 AND admin=1 LIMIT 1").fetchone(),
                      "请先在服务器终端初始化管理员。")
        except sqlite3.Error:
            raise ValueError("请先在服务器终端初始化管理员，并核查数据库。") from None
        addresses = [(network.host, network.port)] if network else [("127.0.0.1", 18766), (args.ip, 19443)]
        for address in addresses:
            with socket.socket(socket.AF_INET, socket.SOCK_STREAM) as probe:
                try:
                    probe.setsockopt(socket.SOL_SOCKET, socket.SO_REUSEADDR, 1)
                    probe.bind(address)
                except OSError:
                    raise ValueError(f"地址 {address[0]} 或端口 {address[1]} 不可用。") from None
        ancestor = folder
        while not os.path.lexists(ancestor):
            ancestor = ancestor.parent
        trusted(ancestor)
        folder.mkdir(mode=0o700, parents=True, exist_ok=True)
        trusted(folder)
        check_units(folder, home, names=services)
        for other in ((APP, PROXY) if network else (HTTP,)):
            other_path = folder / other
            if other_path.is_file() and other_path.read_text().startswith(marker(home)):
                check(control("show", other, "-p", "ActiveState", "--value") == "inactive"
                      and control("show", other, "-p", "UnitFileState", "--value") == "disabled",
                      f"请先停用同一实验目录的 {other}。")
    reuse = not args.dry_run and os.path.lexists(prefix)
    if network:
        if args.dry_run:
            print("HTTP 配置预检通过，未启动服务。入口", network.origin)
            return
    elif reuse:
        trusted(prefix, private=True)
        trusted(prefix / "nginx.conf", private=True)
        check((prefix / "nginx.conf").read_text() == text and not args.cert,
              "代理目录已存在。请保留或单独备份原目录后再变更配置和证书。")
        for sub in TEMPS:
            trusted(prefix / sub, private=True)
        tls_check(prefix / "tls", args.ip)
        ng_test(args, nginx, prefix)
    else:
        with tempfile.TemporaryDirectory(prefix="llm-lab-", dir=None if args.dry_run else home) as tmp:
            stage = Path(tmp) / "proxy"
            stage.mkdir(mode=0o700)
            for sub in TEMPS:
                (stage / sub).mkdir(mode=0o700)
            tls_setup(stage / "tls", args.ip, args.cert, args.key)
            tls_check(stage / "tls", args.ip)
            new_text(stage / "nginx.conf", text)
            if available:
                ng_test(args, nginx, stage)
            else:
                print("未找到 Nginx，仅验证证书和配置生成，未执行 nginx -t。")
            if args.dry_run:
                for name, unit in services.items():
                    new_text(Path(tmp) / name, unit)
                print("已完成离线预检，未写入服务目录或启动进程。")
                return
            stage.rename(prefix)
    installed = []
    try:
        for name, unit in services.items():
            new_text(folder / name, unit)
            installed.append(folder / name)
    except OSError:
        for path in installed:
            path.unlink()
        raise
    control("daemon-reload")
    control("enable", "--now", *services)
    for name in services:
        control("is-active", name)
    print("HTTP 用户服务已启用，入口 " + network.origin if network else f"两个用户服务已启用，入口 https://{args.ip}:19443")
    if not network and (prefix / "tls/ca.crt").is_file():
        print("只分发公开 CA 证书", prefix / "tls/ca.crt")
    try:
        if run("loginctl", "show-user", os.geteuid(), "-p", "Linger", "--value").strip() == b"yes":
            print("当前用户已启用开机自动运行。")
            return
    except (OSError, subprocess.SubprocessError):
        pass
    print("尚未确认无人登录时自动运行。请检查 loginctl show-user \"$USER\" -p Linger，按需要启用 loginctl enable-linger。")


def main(argv=None):
    parser = argparse.ArgumentParser(description=__doc__)
    commands = parser.add_subparsers(dest="action", required=True)
    add = commands.add_parser("install", allow_abbrev=False)
    remove = commands.add_parser("uninstall", allow_abbrev=False)
    for cmd in (add, remove):
        cmd.add_argument("--home", required=True, type=path_arg)
    add.add_argument("--ip")
    add.add_argument("--allow", action="append")
    add.add_argument("--network", type=path_arg, help="HTTP 模式的网络配置文件，修改后重启 llm-lab-http")
    remove.add_argument("--http", action="store_true", help="只移除 HTTP 服务")
    for option in ("nginx", "lib-dir", "venv", "cert", "key"):
        add.add_argument("--" + option, type=path_arg)
    add.add_argument("--demo", action="store_true")
    add.add_argument("--dry-run", action="store_true")
    args = parser.parse_args(argv)
    if sys.platform != "linux":
        parser.error("请在 Ubuntu Linux 运行。")
    folder = Path.home() / ".config/systemd/user"
    old = os.umask(0o077)
    try:
        check(os.geteuid() != 0 or getattr(args, "dry_run", False), "请以普通用户部署。")
        if args.action == "install":
            install(args, folder)
        else:
            trusted(folder)
            uninstall(args.home, folder, args.http)
        return 0
    except ValueError as exc:
        print(str(exc), file=sys.stderr)
    except subprocess.CalledProcessError as exc:
        print(f"命令执行失败，请核查 {Path(exc.cmd[0]).name}。", file=sys.stderr)
    except (OSError, subprocess.TimeoutExpired):
        print("请检查目录、私钥权限、服务依赖与用户会话。", file=sys.stderr)
    finally:
        os.umask(old)
    return 1


if __name__ == "__main__":
    sys.exit(main())
