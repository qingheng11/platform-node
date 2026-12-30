#!/usr/bin/env python3
"""单机调度工作台。--demo 使用纯模拟节点，--home 接入独立的本地计算节点。"""
import argparse
import json
import os
from pathlib import Path
import signal
import sys
from contextlib import nullcontext, contextmanager

if __package__:
    from . import setup_lab, web
    from .engine import Engine
    from .scheduling import POLICIES
else:
    import setup_lab, web
    from engine import Engine
    from scheduling import POLICIES


@contextmanager
def credentials(passwords, path):
    if path is None:
        if not sys.stdout.isatty():
            raise ValueError("请在终端前台启动，后台模式须指定 --credentials-file。")
        print("以下临时口令仅本次有效。请在录屏前隐藏终端。")
        for name, password in passwords.items():
            print(f"{name}  {password}")
        yield
        return
    if sys.platform != "linux":
        raise ValueError("口令文件模式仅支持 Linux。")
    path = path.expanduser().absolute()
    setup_lab.safe_dir(path.parent)
    fd = os.open(path, os.O_WRONLY | os.O_CREAT | os.O_EXCL | os.O_NOFOLLOW, 0o600)
    info = os.fstat(fd)
    try:
        with os.fdopen(fd, "w", encoding="utf-8") as out:
            json.dump(passwords, out, indent=2)
            out.write("\n")
        yield
    finally:
        try:
            if os.path.samestat(path.lstat(), info):
                path.unlink()
        except FileNotFoundError:
            pass


def run(node, args):
    engine = Engine(node, policy=args.policy, timeout_s=args.timeout, reserve_mib=args.reserve_mib,
                    max_wait=args.max_wait)
    try:
        with web.make_server(engine, args.port) as server:
            with credentials(server.passwords, args.credentials_file):
                mode = "离线模拟，数据为合成数据" if node.simulation else "独立单卡，真实推理"
                print(f"{mode}  http://127.0.0.1:{server.server_port}/", flush=True)
                try:
                    server.serve_forever(poll_interval=.25)
                except KeyboardInterrupt:
                    print("等待在途任务结束，随后关闭工作台。", flush=True)
    finally:
        engine.close()


def stop(signum, frame):
    raise KeyboardInterrupt


def main(argv=None):
    parser = argparse.ArgumentParser(description=__doc__)
    mode = parser.add_mutually_exclusive_group(required=True)
    mode.add_argument("--home", type=Path, help="setup_lab.py 初始化的绝对路径")
    mode.add_argument("--demo", action="store_true", help="仅演示流程，不产生实测结果")
    parser.add_argument("--port", type=int, default=18765)
    parser.add_argument("--policy", choices=POLICIES, default="cost")
    parser.add_argument("--calibrate", action="store_true", help="启动前补齐并保存已登记计划的显存预算")
    parser.add_argument("--timeout", type=int, default=120, help="排队超时秒数")
    parser.add_argument("--max-wait", type=int, default=30, help="队首等待保护阈值，单位秒")
    parser.add_argument("--reserve-mib", type=int, default=512, help="调度层显存安全余量")
    parser.add_argument("--credentials-file", type=Path, help="在权限 0700 的目录中新建临时口令文件")
    args = parser.parse_args(argv)
    if not 1 <= args.port <= 65535 or not 0 <= args.max_wait < args.timeout or args.reserve_mib < 0:
        parser.error("请检查端口、排队超时、等待保护和预留显存参数。")
    if not args.demo and sys.platform != "linux":
        parser.error("实测需 Linux。当前平台可运行 --demo。")
    previous = signal.signal(signal.SIGTERM, stop)
    try:
        if args.demo:
            if __package__:
                from .demo_engine import DemoNode
            else:
                from demo_engine import DemoNode
            lock = nullcontext()
        else:
            if __package__:
                from .worker import LocalNode
            else:
                from worker import LocalNode
            home = args.home.expanduser()
            setup_lab.safe_dir(home)
            lock = setup_lab.locked(home)
        with lock:
            node = DemoNode() if args.demo else LocalNode(home)
            if args.calibrate and not args.demo:
                print("核对模型计划和显存预算，首次运行可能需要几分钟。", flush=True)
                node.calibrate()
            run(node, args)
        return 0
    except BlockingIOError:
        print("同一目录正运行其他实验，请稍后重试。", file=sys.stderr)
    except FileExistsError:
        print("口令文件已存在，请指定新文件。", file=sys.stderr)
    except (OSError, KeyError, TypeError, json.JSONDecodeError):
        print("启动失败，请检查目录、端口或节点配置。", file=sys.stderr)
    except ValueError as exc:
        print(str(exc), file=sys.stderr)
    except KeyboardInterrupt:
        return 130
    finally:
        signal.signal(signal.SIGTERM, previous)
    return 1


if __name__ == "__main__":
    sys.exit(main())
