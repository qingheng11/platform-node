#!/usr/bin/env python3
"""独立单卡实验节点。仅用本机可信文件，不安装系统服务。

python3 thesis/setup_lab.py init --home ~/.local/share/llm-lab --bin /path/compute-node --gpu 0
python3 thesis/setup_lab.py add --home ~/.local/share/llm-lab --name qwen --model /path/m.gguf --runtime /path/llama
python3 thesis/setup_lab.py serve --home ~/.local/share/llm-lab
"""

import argparse
import ctypes
import json
import os
import re
import runpy
import shutil
import stat
import subprocess
import sys
import tempfile
from contextlib import contextmanager
from pathlib import Path


GPU = re.compile(r"GPU-[a-fA-F0-9]{8}(?:-[a-fA-F0-9]{4}){3}-[a-fA-F0-9]{12}")
NAME = re.compile(r"[a-zA-Z0-9][a-zA-Z0-9_.-]{0,47}")
PREPARE = Path(__file__).resolve().parents[1] / "scripts/platform-node/prepare-model.py"


def require(condition, message):
    if not condition:
        raise ValueError(message)


def safe_dir(path, create=False, private=True):
    """Follow the Rust node's private_fs owner and ancestor rules."""
    uid = os.geteuid()
    require(path.is_absolute() and ".." not in path.parts, "请指定不含上级跳转的绝对路径。")
    for item in [*reversed(path.parents), path]:
        try:
            info = item.lstat()
        except FileNotFoundError:
            if not create:
                raise
            item.mkdir(mode=0o700)
            info = item.lstat()
        sticky = info.st_uid == 0 and info.st_mode & stat.S_ISVTX
        require(stat.S_ISDIR(info.st_mode) and info.st_uid in (0, uid)
                and (sticky or not info.st_mode & 0o022), "路径含链接、异常所有者或可被他人改写。")
    if private:
        require(info.st_uid == uid and stat.S_IMODE(info.st_mode) == 0o700,
                "实验目录需归当前用户所有且权限为 0700。")


def check_bin(path):
    safe_dir(path.parent, private=False)
    info = path.lstat()
    require(stat.S_ISREG(info.st_mode) and info.st_uid in (0, os.geteuid())
            and not info.st_mode & 0o7022 and os.access(path, os.X_OK), "节点程序权限无效。")
    with path.open("rb") as stream:
        header = stream.read(20)
    require(header[:6] == b"\x7fELF\x02\x01" and header[18:20] == b"\x3e\x00",
            "请使用直接编译的 Linux x86_64 compute-node 程序，不能使用安装包装脚本。")


def read_private(path):
    info = path.lstat()
    require(stat.S_ISREG(info.st_mode) and info.st_nlink == 1 and info.st_uid == os.geteuid()
            and not info.st_mode & 0o077 and info.st_size <= 65536, "配置文件权限或大小无效。")
    data = json.loads(path.read_text(encoding="utf-8"))
    require(type(data) is dict, "配置无效。")
    return data


def gpu_map():
    result = subprocess.run(
        ["nvidia-smi", "--query-gpu=index,uuid", "--format=csv,noheader,nounits"],
        capture_output=True, check=True, timeout=15, text=True,
    )
    cards = {}
    for line in result.stdout.splitlines():
        index, value = (part.strip() for part in line.split(","))
        # Match gpu_scope.rs, which normalizes the hexadecimal portion.
        value = value[:4] + value[4:].lower()
        require(index.isascii() and index.isdecimal() and GPU.fullmatch(value)
                and int(index) not in cards and value not in cards.values(), "无法唯一确认物理显卡。")
        cards[int(index)] = value
    return cards


def layout(home, binary, gpu):
    require(type(binary) is str and type(gpu) is str and GPU.fullmatch(gpu), "节点配置无效。")
    check_bin(Path(binary))
    state, config = home / "data", home / "config"
    paths = {
        "config": config / "compute-node/config.json", "state": state,
        "models": state / "Content/Models", "environments": state / "Content/Environments",
        "logs": state / "logs", "runtime": state / "run", "socket": state / "run/control.sock",
    }
    require(home != Path("/") and home.is_absolute() and ":" not in str(home)
            and str(home).isprintable() and len(os.fsencode(paths["socket"])) < 108,
            "实验根目录必须为有效绝对路径，且本机套接字路径不能超过 107 字节。")
    return {"schema": 1, "bin": binary, "config_home": str(config), "data_dir": str(state),
            "gpu_uuid": gpu, "paths": {key: str(path) for key, path in paths.items()}}


def check_paths(lab):
    paths = lab["paths"]
    for key in ("state", "models", "environments", "logs", "runtime"):
        safe_dir(Path(paths[key]))
    safe_dir(Path(lab["config_home"]))
    config = Path(paths["config"])
    safe_dir(config.parent)
    require(read_private(config) == {"schema_version": 1, "data_dir": lab["data_dir"]},
            "节点配置与实验目录不匹配。")
    safe_dir(Path(paths["state"]) / "model-plans")


def load_lab(home):
    home = Path(home).expanduser()
    safe_dir(home)
    lab = read_private(home / "lab.json")
    require(type(lab.get("schema")) is int and lab == layout(home, lab.get("bin"), lab.get("gpu_uuid")),
            "实验配置与当前目录不匹配。")
    check_paths(lab)
    return lab


def node_env(lab):
    # Do not inherit personal node settings, service endpoints or tokens.
    return {"PATH": "/usr/local/bin:/usr/bin:/bin:/usr/lib/wsl/lib", "LANG": "C.UTF-8",
            "HOME": str(Path(lab["config_home"]).parent), "XDG_CONFIG_HOME": lab["config_home"],
            "XDG_DATA_HOME": lab["data_dir"], "COMPUTE_NODE_DATA_DIR": lab["data_dir"],
            "THESIS_GPU_UUID": lab["gpu_uuid"], "CUDA_VISIBLE_DEVICES": lab["gpu_uuid"]}


def node_command(lab, *args):
    return [lab["bin"], *args, "--data-dir", lab["data_dir"]] + ([] if args[0] == "serve" else ["--json"])


@contextmanager
def locked(home):
    import fcntl
    fd = os.open(home, os.O_RDONLY | os.O_DIRECTORY | os.O_NOFOLLOW)
    try:
        fcntl.flock(fd, fcntl.LOCK_EX | fcntl.LOCK_NB)
        yield
    finally:
        os.close(fd)


def publish(source, dest):
    """Linux renameat2(RENAME_NOREPLACE), including for empty directories."""
    rename = getattr(ctypes.CDLL(None, use_errno=True), "renameat2", None)
    require(rename is not None, "需要支持 renameat2 的 Linux 系统。")
    if rename(-100, os.fsencode(source), -100, os.fsencode(dest), 1):
        err = ctypes.get_errno()
        raise OSError(err, os.strerror(err))


def save_new(path, data):
    with path.open("x", encoding="utf-8") as file:
        json.dump(data, file, indent=2)
        file.write("\n")


def init(args):
    home = args.home.expanduser()
    cards = gpu_map()
    require(args.gpu in cards, "指定显卡序号不存在。")
    lab = layout(home, str(args.bin.expanduser().absolute()), cards[args.gpu])
    safe_dir(home, create=True)
    with locked(home):
        require(not any(home.iterdir()), "实验根目录必须为空，未改动现有文件。")
        result = subprocess.run(node_command(lab, "init"), env=node_env(lab), capture_output=True,
                                check=True, timeout=30)
        response = json.loads(result.stdout)
        require(isinstance(response, dict) and response.get("paths") == lab["paths"],
                "初始化返回的路径不属于本实验。")
        (home / "data/model-plans").mkdir(mode=0o700)
        check_paths(lab)
        save_new(home / "lab.json", lab)
    print("独立实验节点已初始化，已绑定指定物理显卡。")


def add(args):
    home = args.home.expanduser()
    lab = load_lab(home)
    name = args.name
    require(NAME.fullmatch(name) and NAME.fullmatch(args.variant), "计划名和量化名应为 1 至 48 位安全名称。")
    require(512 <= args.context_tokens <= 32768 and 1 <= args.output_tokens <= 2048
            and args.output_tokens < args.context_tokens, "上下文或最大输出长度无效。")
    manual = args.vram_mib is not None
    if manual:
        memory = 4096 if args.memory_mib is None else args.memory_mib
        require(0 < args.vram_mib < 2**32 and 0 < memory < 2**32, "显存和主存预算必须是正整数 MiB。")
    else:
        require(args.memory_mib is None, "手动预算需要指定 --vram-mib。")
    model, runtime = args.model.expanduser().resolve(strict=True), args.runtime.expanduser().resolve(strict=True)
    require(model.suffix.lower() == ".gguf" and model.is_file() and runtime.is_dir()
            and not re.search(r"-\d{5}-of-\d{5}\.gguf$", model.name, re.I),
            "需要单文件 GGUF 及本机 llama.cpp 运行目录。")
    with model.open("rb") as file:
        require(file.read(4) == b"GGUF", "模型不是 GGUF 文件。")
    helpers = runpy.run_path(str(PREPARE))
    for entry in runtime.iterdir():
        if helpers["runtime_file"](entry.name):
            require(entry.resolve(strict=True).parent == runtime and len(entry.name) <= 128,
                    "运行目录的库链接必须指向同一目录，文件名最长 128 字节。")
    paths = lab["paths"]
    targets = (Path(paths["models"]) / f"{name}.gguf", Path(paths["environments"]) / f"local-{name}",
               Path(paths["state"]) / "model-plans" / f"{name}.json")
    with locked(home), tempfile.TemporaryDirectory(dir=home, prefix="prepare-") as folder:
        require(not any(os.path.lexists(p) for p in targets), "计划或制品已存在，请另选名称。")
        stage = Path(folder)
        (stage / "runtime").mkdir(mode=0o700)
        files = helpers["prepare_runtime"](runtime, stage / "runtime", None)
        require(len(files) <= 128, "环境文件过多，最多允许 128 个。")
        require(manual or "llama-fit-params" in files,
                "自动评估需要 llama-fit-params。也可指定 --vram-mib 手动预算。")
        shutil.copyfile(model, stage / "model")
        sha = helpers["digest"](stage / "model")
        if args.model_sha256:
            require(sha == args.model_sha256.lower(), "模型摘要不符。")
        plan = {
            "schema_version": 1, "model_id": name, "variant_id": args.variant,
            "model_file": targets[0].name, "model_sha256": sha,
            "runtime_id": targets[1].name, "runtime_files": files,
            "context_tokens": args.context_tokens, "output_tokens": args.output_tokens,
            "parallel_slots": 1, "idle_unload_seconds": 600, "cpu_threads": 4, "gpu_layers": 999,
            "resource_mode": "manual" if manual else "auto", "gpu_uuid": lab["gpu_uuid"], "max_gpus": 1,
        }
        if manual:
            plan.update(vram_mib=args.vram_mib, memory_mib=memory)
        save_new(stage / "plan", plan)
        # The plan appears last. Roll back only files installed by this call.
        installed = []
        try:
            for source, target in zip(("model", "runtime", "plan"), targets):
                publish(stage / source, target)
                installed.append((target, stage / source))
        except (OSError, KeyboardInterrupt):
            for target, source in reversed(installed):
                publish(target, source)
            raise
    print("模型与运行环境已复制至独立实验目录，计划限定单卡、单并发。")


def serve(args):
    lab = load_lab(args.home)
    require(lab["gpu_uuid"] in gpu_map().values(), "绑定显卡不可用，未切换到其他显卡。")
    for path in (Path(lab["data_dir"]) / "model-plans").glob("*.json"):
        plan = read_private(path)
        require(plan.get("gpu_uuid") == lab["gpu_uuid"] and type(plan.get("max_gpus")) is int
                and plan["max_gpus"] == 1,
                "检测到未绑定实验显卡的计划，拒绝启动。")
    os.execve(lab["bin"], node_command(lab, "serve"), node_env(lab))


def main(argv=None):
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    commands = parser.add_subparsers(required=True)
    for action in (init, add, serve):
        cmd = commands.add_parser(action.__name__, allow_abbrev=False)
        cmd.add_argument("--home", type=Path, required=True)
        cmd.set_defaults(action=action)
        if action is init:
            cmd.add_argument("--bin", type=Path, required=True, help="直接编译的节点 ELF 路径")
            cmd.add_argument("--gpu", type=int, required=True, help="nvidia-smi 序号")
        elif action is add:
            cmd.add_argument("--name", required=True)
            cmd.add_argument("--model", type=Path, required=True)
            cmd.add_argument("--runtime", type=Path, required=True)
            cmd.add_argument("--model-sha256")
            cmd.add_argument("--variant", default="local")
            cmd.add_argument("--vram-mib", type=int, help="指定后使用手动预算，默认自动")
            cmd.add_argument("--memory-mib", type=int, help="手动模式下默认 4096 MiB")
            cmd.add_argument("--context-tokens", type=int, default=2048)
            cmd.add_argument("--output-tokens", type=int, default=256)
    args = parser.parse_args(argv)
    if sys.platform != "linux":
        parser.error("请在 Linux 上运行。")
    old = os.umask(0o077)
    try:
        args.action(args)
    except (ValueError, OSError, RuntimeError, subprocess.SubprocessError) as exc:
        if isinstance(exc, ValueError) and not isinstance(exc, json.JSONDecodeError):
            print(str(exc), file=sys.stderr)
        else:
            print("操作失败，请检查节点程序、目录权限、剩余空间及显卡驱动。", file=sys.stderr)
        return 1
    finally:
        os.umask(old)
    return 0


if __name__ == "__main__":
    sys.exit(main())
