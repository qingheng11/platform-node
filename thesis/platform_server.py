"""Single-worker scheduler with loopback, explicit private HTTP or proxied TLS."""
import argparse
import contextlib
import getpass
import os
from pathlib import Path
import signal
import sys
import threading
import warnings

from . import setup_lab
from .network import read_network
from .store import Store


def db_path(home, demo):
    return home / ("demo-data" if demo else "platform-data") / "lab.sqlite3"


def bootstrap(store, username):
    if store.has_users():
        raise ValueError("已初始化，未更改账号。")
    if not sys.stdin.isatty():
        raise ValueError("请在交互终端中初始化管理员。")
    with warnings.catch_warnings():
        warnings.simplefilter("error", getpass.GetPassWarning)
        print(f"推理调度实验室 · 创建管理员 {username}")
        secret = getpass.getpass("设置新密码（12–128 个字符，输入不回显）：")
        if secret != getpass.getpass("再次输入密码："):
            raise ValueError("两次输入不一致，请重新执行。")
    store.bootstrap(username, secret)
    print("管理员已创建。请使用自己的新密码登录网页。")


def serve(args, home):
    from .engine import Engine
    from .platform_api import create_app, parse_origin
    from .start import own_node
    from .worker import LocalNode
    from .catalog import Catalog
    from .resources import Resources
    from .demo_engine import DemoNode
    import uvicorn

    static = Path(__file__).with_name("frontend") / "dist"
    if not (static / "index.html").is_file() or not (static / "assets").is_dir():
        raise ValueError("前端尚未构建。请在 thesis/frontend 运行 npm ci 和 npm run build。")
    network = read_network(args.network) if args.network else None
    bind, port = (network.host, network.port) if network else ("127.0.0.1", args.port or 18766)
    origin = network.origin if network else args.origin or f"http://127.0.0.1:{port}"
    parse_origin(origin, network)
    with setup_lab.locked(home), contextlib.closing(Store(db_path(home, args.demo))) as store:
        if not store.has_users():
            raise ValueError("请先在本机运行 --init-admin 配置管理员。")
        store.interrupt_stale()
        catalog = None if args.demo else Catalog(home)
        with contextlib.nullcontext() if args.demo else own_node(home) as child:
            node = DemoNode() if args.demo else LocalNode(home)
            if not args.demo:
                node.calibrate()
            with contextlib.ExitStack() as stack:
                engine = stack.enter_context(contextlib.closing(Engine(node, store=store)))
                resources = (stack.enter_context(contextlib.closing(Resources(home, catalog, engine)))
                             if catalog else None)
                app = create_app(engine, store, origin, static_dir=static, network=network, resources=resources)
                config = uvicorn.Config(app, host=bind, port=port, workers=1,
                                        access_log=False, proxy_headers=False, server_header=False,
                                        log_level="warning", ws="none", timeout_keep_alive=5)
                server = uvicorn.Server(config)
                done = threading.Event()

                def watch():
                    while not done.wait(1):
                        if (child is not None and child.poll() is not None) or not engine.loop.is_alive():
                            server.should_exit = True
                            return

                watcher = threading.Thread(target=watch, name="node-health", daemon=True)
                watcher.start()
                try:
                    print(("离线模拟" if args.demo else "单卡实测") + " · 工作台 " + origin, flush=True)
                    server.run()
                    if (child is not None and child.poll() is not None) or not engine.loop.is_alive():
                        raise ValueError("计算节点或调度线程意外停止，退出以便服务管理器重启。")
                    if not server.started:
                        raise ValueError("未能启动工作台。")
                finally:
                    done.set()
                    watcher.join()


def main(argv=None):
    p = argparse.ArgumentParser(description=__doc__)
    p.add_argument("--home", type=Path, required=True, help="单卡节点的 state 目录")
    p.add_argument("--demo", action="store_true", help="独立模拟库，不启动真实计算节点")
    p.add_argument("--port", type=int, help="本机端口，默认 18766")
    p.add_argument("--network", type=Path, help="local 或 lan 模式的 HTTP 网络 JSON 文件")
    p.add_argument("--origin", help="与浏览器一致的来源，含协议及端口")
    p.add_argument("--init-admin", metavar="USER", help="交互设置首位管理员，不启动服务")
    args = p.parse_args(argv)
    if args.network and (args.origin is not None or args.port is not None):
        p.error("--network 不能与 --origin 或 --port 混用。")
    if sys.platform != "linux" or args.port is not None and not 1 <= args.port <= 65535:
        p.error("请使用 Linux 与有效的端口。")
    home = args.home.expanduser().absolute()
    old = os.umask(0o077)
    # Uvicorn replays SIGTERM after draining requests. Let the node and
    # SQLite context managers finish before the process exits.
    from .lab import stop
    previous = signal.signal(signal.SIGTERM, stop)
    try:
        setup_lab.safe_dir(home, create=args.demo)
        if not args.demo:
            setup_lab.load_lab(home)
        if args.init_admin:
            with contextlib.closing(Store(db_path(home, args.demo))) as store:
                bootstrap(store, args.init_admin)
        else:
            serve(args, home)
        return 0
    except BlockingIOError:
        print("该目录正由另一个工作台使用，请先停止旧进程。", file=sys.stderr)
    except (OSError, EOFError, getpass.GetPassWarning):
        print("请核对节点目录、依赖、权限与终端。", file=sys.stderr)
    except ValueError as exc:
        print(str(exc), file=sys.stderr)
    except KeyboardInterrupt:
        return 0
    finally:
        signal.signal(signal.SIGTERM, previous)
        os.umask(old)
    return 1


if __name__ == "__main__":
    sys.exit(main())
