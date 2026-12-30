"""Private GGUF catalog for the single-GPU service.

The server owns setup_lab.locked(home). Rust sees only published *.json plans.
Names and disabled plans are kept separately, without changing the Rust schema.
"""
from collections import Counter
from contextlib import contextmanager
from functools import lru_cache
import hashlib
import json
import os
from pathlib import Path
import re
import shutil
import stat
import struct
import tempfile
from threading import Lock

from . import setup_lab
from .setup_lab import require, safe_dir, read_private, publish


# general.file_type is llama_ftype, not the ggml tensor type.
# https://github.com/ggml-org/llama.cpp/blob/master/include/llama.h
_TYPES = {
    0: "F32", 1: "F16", 2: "Q4_0", 3: "Q4_1", 7: "Q8_0", 8: "Q5_0", 9: "Q5_1",
    10: "Q2_K", 11: "Q3_K_S", 12: "Q3_K_M", 13: "Q3_K_L", 14: "Q4_K_S",
    15: "Q4_K_M", 16: "Q5_K_S", 17: "Q5_K_M", 18: "Q6_K", 19: "IQ2_XXS",
    20: "IQ2_XS", 21: "Q2_K_S", 22: "IQ3_XS", 23: "IQ3_XXS", 24: "IQ1_S",
    25: "IQ4_NL", 26: "IQ3_S", 27: "IQ3_M", 28: "IQ2_S", 29: "IQ2_M",
    30: "IQ4_XS", 31: "IQ1_M", 32: "BF16", 36: "TQ1_0", 37: "TQ2_0",
    38: "MXFP4_MOE", 39: "NVFP4", 40: "Q1_0", 41: "Q2_0", 42: "F8_E4M3",
}
_WIDTH = {0: 1, 1: 1, 2: 2, 3: 2, 4: 4, 5: 4, 6: 4, 7: 1, 10: 8, 11: 8, 12: 8}
_BAD = "无效、截断或不支持的 GGUF 文件头。"
_COMPONENT = re.compile(r"[a-zA-Z0-9_-][a-zA-Z0-9_.-]{0,127}")
_SHA = re.compile(r"[a-fA-F0-9]{64}")


def _id(name):
    require(isinstance(name, str) and setup_lab.NAME.fullmatch(name),
            "标识须以字母或数字开头，限 1 至 48 个字母、数字、点、下划线或短横线。")
    return name


def _display(text):
    require(isinstance(text, str) and text.isprintable() and 1 <= len(text.strip()) <= 96,
            "展示名称须为 1 至 96 个可打印字符。")
    return text.strip()


def _component(name):
    require(isinstance(name, str) and _COMPONENT.fullmatch(name), "模型计划中的文件名无效。")
    return name


@contextmanager
def _regular(path):
    """Use a single fd, including permissions/type checks, for the whole read."""
    fd = os.open(path, os.O_RDONLY | os.O_NOFOLLOW | os.O_NONBLOCK)
    try:
        info = os.fstat(fd)
        require(stat.S_ISREG(info.st_mode) and info.st_uid == os.geteuid()
                and info.st_nlink == 1 and not info.st_mode & 0o7022,
                "需要当前用户拥有、无链接且其他用户不可改写的普通文件。")
        with os.fdopen(fd, "rb", closefd=False) as stream:
            yield stream, info
    finally:
        os.close(fd)


def _header(stream, size):
    """Read bounded GGUF v2/v3 metadata, skipping tokenizer arrays and tensor data."""
    limit = min(size, 96 << 20)

    def read(n):
        require(0 <= n <= limit - stream.tell(), _BAD)
        raw = stream.read(n)
        require(len(raw) == n, _BAD)
        return raw

    def skip(n):
        require(0 <= n <= limit - stream.tell(), _BAD)
        stream.seek(n, os.SEEK_CUR)

    def count():
        return struct.unpack("<Q", read(8))[0]

    def string():
        length = count()
        require(length <= 4096, _BAD)
        try:
            return read(length).decode("utf-8")
        except UnicodeDecodeError:
            raise ValueError(_BAD) from None

    magic, version, tensors, pairs = struct.unpack("<4sIQQ", read(24))
    require(magic == b"GGUF" and version in (2, 3) and 1 <= tensors <= 1_000_000
            and 0 <= pairs <= 65536, _BAD)
    values = {}
    string_budget = 1_000_000
    for _ in range(pairs):
        key = string()
        kind = struct.unpack("<I", read(4))[0]
        if key in ("general.name", "general.basename", "general.size_label", "general.architecture"):
            require(kind == 8 and key not in values, _BAD)
            values[key] = string().strip()
        elif key in ("general.file_type", "split.count", "split.no"):
            require(kind in (0, 2, 4, 10) and key not in values, _BAD)
            values[key] = int.from_bytes(read(_WIDTH[kind]), "little")
        elif kind == 8:
            skip(count())
        elif kind == 9:
            element = struct.unpack("<I", read(4))[0]
            n = count()
            if element == 8:
                string_budget -= n
                require(string_budget >= 0, _BAD)
                for _ in range(n):
                    skip(count())
            else:
                require(element in _WIDTH, _BAD)
                skip(n * _WIDTH[element])
        else:
            require(kind in _WIDTH, _BAD)
            skip(_WIDTH[kind])
    require(values.get("split.count", 1) == 1 and values.get("split.no", 0) == 0,
            "暂不支持分片模型，请使用完整的单文件 GGUF。")
    # A tensor descriptor has at least a name length, rank, dimension, type and offset.
    require(size - stream.tell() > 32 * tensors, _BAD)
    base, scale = values.get("general.basename"), values.get("general.size_label")
    label = values.get("general.name") or base or values.get("general.architecture") or ""
    if base and scale:
        label = base if scale.casefold() in base.casefold() else f"{base}-{scale}"
    if not label.isprintable() or len(label) > 96:
        label = ""
    return dict(display_name=label, variant=_TYPES.get(values.get("general.file_type"), ""),
                size_bytes=size)


def inspect_gguf(path):
    """Inspect a completed local file, including an unpublished download."""
    try:
        with _regular(path) as (stream, info):
            return _header(stream, info.st_size)
    except OSError:
        raise ValueError("无法读取模型，请检查文件权限及链接。") from None


@lru_cache(maxsize=512)
def _preview(path, signature):
    # The signature (including ctime) keys the preview only. Never trust the
    # preview when importing; the copy and validation use the same open fd.
    try:
        return inspect_gguf(path), None
    except ValueError as exc:
        return {}, str(exc)


def _metadata(path):
    info = path.lstat()
    return _preview(path, (info.st_dev, info.st_ino, info.st_size, info.st_ctime_ns))


def _source(filename):
    require(isinstance(filename, str) and filename.isprintable() and not filename.startswith(".")
            and not any(c in filename for c in "/\\:") and filename.lower().endswith(".gguf")
            and len(filename.encode("utf-8")) <= 255, "请从导入目录中选择 GGUF 文件。")
    require(not re.search(r"-\d{5}-of-\d{5}\.gguf$", filename, re.I), "不支持分片文件。")
    return filename


def _digest(stream, out=None, progress=None, size=0):
    digest = hashlib.sha256()
    while chunk := stream.read(4 << 20):
        digest.update(chunk)
        if out is not None:
            out.write(chunk)
        if progress:
            progress(stream.tell(), size)
    return digest.hexdigest()


def _write(path, data):
    with path.open("x", encoding="utf-8") as out:
        os.fchmod(out.fileno(), 0o600)
        json.dump(data, out, ensure_ascii=False)
        out.flush()
        os.fsync(out.fileno())


class Catalog:
    """All model ids refer only to plans in this lab. No platform configuration."""

    def __init__(self, home):
        self.home = Path(home)
        lab = setup_lab.load_lab(self.home)
        self.pin = lab["gpu_uuid"]
        self.plans = Path(lab["paths"]["state"]) / "model-plans"
        self.models = Path(lab["paths"]["models"])
        self.environments = Path(lab["paths"]["environments"])
        self.imports = self.home / "imports"
        self.root = self.home / "catalog"
        self.disabled = self.root / "disabled"
        self.archived = self.root / "archived"
        self.labels = self.root / "labels"
        for folder in (self.imports, self.root, self.disabled, self.archived, self.labels):
            safe_dir(folder, create=True)
        self.journal = self.root / "pending.json"
        self.purge_stage = self.models / ".purge-pending"
        self._writer = Lock()
        self._reader = Lock()
        self._recover()

    def _folder(self, state):
        require(state in ("enabled", "disabled", "archived"), "未知目录状态。")
        return {"enabled": self.plans, "disabled": self.disabled, "archived": self.archived}[state]

    def _entries(self):
        entries = {}
        for state in ("enabled", "disabled", "archived"):
            folder = self._folder(state)
            safe_dir(folder)
            for plan in sorted(folder.glob("*.json")):
                name = _id(plan.stem)
                require(name not in entries, "发现重复模型标识，请先核对模型目录。")
                spec = read_private(plan)
                require(spec.get("gpu_uuid") == self.pin and spec.get("max_gpus") == 1,
                        "模型计划与当前单卡实验不匹配。")
                entries[name] = state, spec
        return entries

    def _describe(self, name, state, spec):
        path = self.models / _component(spec["model_file"])
        try:
            metadata, _ = _metadata(path)
            info = path.lstat()
            size = info.st_size if stat.S_ISREG(info.st_mode) else 0
        except FileNotFoundError:
            size, metadata = 0, {}
        label = metadata.get("display_name") or name
        try:
            label = _display(read_private(self.labels / (name + ".json"))["display_name"])
        except FileNotFoundError:
            pass
        return dict(name=name, display_name=label, variant=metadata.get("variant") or spec["variant_id"],
                    runtime_id=spec["runtime_id"], size_bytes=size, enabled=state == "enabled",
                    archived=state == "archived", sha256=spec["model_sha256"],
                    context_tokens=spec["context_tokens"], output_tokens=spec.get("output_tokens", 64))

    def list_models(self):
        with self._reader:
            safe_dir(self.models)
            safe_dir(self.labels)
            return [self._describe(name, *row) for name, row in self._entries().items()]

    def inventory(self):
        """Report logical GGUF sizes once per file, never hash weights on a read."""
        with self._reader:
            safe_dir(self.models)
            safe_dir(self.labels)
            entries = self._entries()
            refs = Counter(spec["model_file"] for _, spec in entries.values())
            usage = shutil.disk_usage(self.models)
            sizes, rows = {}, []
            for name, (state, spec) in entries.items():
                row = self._describe(name, state, spec)
                filename = spec["model_file"]
                sizes[filename] = row["size_bytes"]
                row["purgeable"] = False
                if state == "archived" and row["size_bytes"] and refs[filename] == 1:
                    try:
                        with _regular(self.models / filename):
                            row["purgeable"] = (spec.get("model_id") == name
                                                and filename == name + ".gguf")
                    except (OSError, ValueError):
                        pass
                rows.append(row)
            return rows, dict(total_bytes=usage.total, free_bytes=usage.free,
                              models_bytes=sum(sizes.values()),
                              reclaimable_bytes=sum(r["size_bytes"] for r in rows if r["purgeable"]))

    def _purge_target(self, name, sha256):
        safe_dir(self.models)
        safe_dir(self.labels)
        entries = self._entries()
        require(name in entries and entries[name][0] == "archived", "仅可清理已归档的模型文件。")
        spec = entries[name][1]
        filename = name + ".gguf"
        require(spec.get("model_id") == name and spec.get("model_file") == filename
                and sum(p["model_file"] == filename for _, p in entries.values()) == 1,
                "模型文件与标识不匹配或仍被其他计划引用，无法清理。")
        require(isinstance(sha256, str) and _SHA.fullmatch(sha256)
                and spec["model_sha256"] == sha256, "请刷新目录后重新确认 SHA256。")
        return self.models / filename

    def purge(self, name, confirm_name, sha256, authorize, progress=None):
        """Keep the archive, labels, runtime and original import. Only remove this private copy."""
        require(_id(name) == confirm_name, "请输入完整的模型标识以确认清理。")
        with self._writer:
            with self._reader:
                path = self._purge_target(name, sha256)
            with _regular(path) as (stream, info):
                require(_digest(stream, progress=progress, size=info.st_size) == sha256.lower(),
                        "模型 SHA256 校验失败，文件已保留。")
                with self._reader:
                    self._purge_target(name, sha256)
                    current = path.lstat()
                    require(os.path.samestat(current, info) and current.st_ctime_ns == info.st_ctime_ns
                            and current.st_nlink == 1, "校验期间文件已变化，请刷新目录。")
                    # Legacy registrations may derive their name solely from the GGUF header.
                    if not os.path.lexists(self.labels / (name + ".json")):
                        label = _metadata(path)[0].get("display_name") or name
                        with tempfile.TemporaryDirectory(dir=self.root) as tmp:
                            self._put_label(name, label, Path(tmp))
                    # A racing replacement must never be unlinked. Isolate first, then verify
                    # the moved inode against the open descriptor before final authorization.
                    staged = self.purge_stage
                    require(not os.path.lexists(staged), "发现未完成的清理，请先核对模型目录。")
                    with tempfile.TemporaryDirectory(dir=self.root) as tmp:
                        _write(Path(tmp) / "pending", dict(action="purge", name=name, inode=info.st_ino,
                                                           device=info.st_dev))
                        publish(Path(tmp) / "pending", self.journal)
                    try:
                        publish(path, staged)
                        moved = staged.lstat()
                        require(os.path.samestat(moved, info) and moved.st_nlink == 1
                                and moved.st_mtime_ns == info.st_mtime_ns,
                                "文件已变化，清理已中止。")
                        authorize()
                        require(os.path.samestat(staged.lstat(), info)
                                and os.fstat(stream.fileno()).st_ctime_ns == moved.st_ctime_ns,
                                "清理期间文件已变化，操作已中止。")
                        staged.unlink()
                    except BaseException:
                        self._recover()
                        raise
                    self.journal.unlink()

    def _runtime_specs(self):
        specs = {}
        for name, (_, plan) in self._entries().items():
            runtime = _component(plan["runtime_id"])
            files = plan["runtime_files"]
            require(isinstance(files, dict) and 1 <= len(files) <= 128 and "llama-server" in files,
                    "运行环境清单无效。")
            row = specs.setdefault(runtime, dict(files=files, models=[]))
            require(row["files"] == files, "同一环境具有冲突的清单，请先核对配置。")
            row["models"].append(name)
        return specs

    def runtimes(self):
        result = []
        with self._reader:
            for runtime, row in self._runtime_specs().items():
                folder = self.environments / runtime
                files = row["files"]
                size = 0
                ready = True
                try:
                    safe_dir(folder)
                    for filename in files:
                        info = (folder / _component(filename)).lstat()
                        ready &= (stat.S_ISREG(info.st_mode) and info.st_uid == os.geteuid()
                                  and info.st_nlink == 1 and not info.st_mode & 0o7022)
                        if filename in ("llama-server", "llama-fit-params"):
                            ready &= bool(info.st_mode & 0o100)
                        size += info.st_size
                    ready &= len(list(folder.iterdir())) == len(files)
                except (OSError, ValueError):
                    ready = False
                result.append(dict(runtime_id=runtime, models=row["models"], files=len(files),
                                   size_bytes=size, automatic=ready and "llama-fit-params" in files))
        return result

    def scan(self):
        safe_dir(self.imports)
        result = []
        for path in self.imports.iterdir():
            if path.name.startswith(".") or not path.name.lower().endswith(".gguf") or not path.name.isprintable():
                continue
            require(len(result) < 256, "单次最多扫描 256 个文件，请整理导入目录。")
            try:
                _source(path.name)
                metadata, error = _metadata(path)
                if error:
                    raise ValueError(error)
                result.append(dict(filename=path.name, error=None, **metadata))
            except FileNotFoundError:
                continue
            except ValueError as exc:
                result.append(dict(filename=path.name, error=str(exc), display_name="", variant="", size_bytes=0))
        return sorted(result, key=lambda item: item["filename"])

    def _verify_runtime(self, runtime, *, automatic=True):
        with self._reader:
            available = self._runtime_specs()
        require(_component(runtime) in available, "请选择实验室中已登记的运行环境。")
        files = available[runtime]["files"]
        require(not automatic or "llama-fit-params" in files, "此运行环境不支持显存自动评估。")
        folder = self.environments / runtime
        safe_dir(folder)
        require({entry.name for entry in folder.iterdir()} == files.keys(), "运行环境文件清单已变化。")
        for filename, expected in files.items():
            with _regular(folder / _component(filename)) as (stream, info):
                if filename in ("llama-server", "llama-fit-params"):
                    require(info.st_mode & 0o100 and stream.read(4) == b"\x7fELF", "运行程序无效或不可执行。")
                    stream.seek(0)
                require(_digest(stream) == expected.lower(), "运行环境 SHA256 校验失败。")
        return files

    def _put_label(self, name, display_name, stage):
        _write(stage / "label", {"display_name": _display(display_name)})
        target = self.labels / (name + ".json")
        if os.path.lexists(target):
            read_private(target)
        os.replace(stage / "label", target)

    def rename(self, name, display_name):
        with self._writer, self._reader, tempfile.TemporaryDirectory(dir=self.root) as tmp:
            entries = self._entries()
            require(_id(name) in entries, "未登记该模型。")
            self._put_label(name, display_name, Path(tmp))
            return self._describe(name, *entries[name])

    def _import_targets(self, name):
        return (self.models / (name + ".gguf"), self.labels / (name + ".json"), self.plans / (name + ".json"))

    def _recover(self):
        """Roll back unpublished validation on startup. Never remove a replacement file."""
        if not os.path.lexists(self.journal):
            return
        tx = read_private(self.journal)
        name = _id(tx["name"])
        if tx["action"] == "purge":
            safe_dir(self.models)
            if os.path.lexists(self.purge_stage):
                info = self.purge_stage.lstat()
                require((info.st_dev, info.st_ino) == (tx["device"], tx["inode"]),
                        "待清理文件已被替换，需手动核对。")
                publish(self.purge_stage, self.models / (name + ".gguf"))
        elif tx["action"] == "import":
            targets = self._import_targets(name)
            for target, inode in reversed(list(zip(targets, tx["inodes"], strict=True))):
                if os.path.lexists(target):
                    require(target.lstat().st_ino == inode, "导入文件已被替换，需手动核对。")
                    target.unlink()
        else:
            src = self._folder(tx["action"]) / (name + ".json")
            dst = self._folder(tx["target"]) / (name + ".json")
            if os.path.lexists(dst):
                require(dst.lstat().st_ino == tx["inode"], "计划已被替换，需手动核对。")
                publish(dst, src)
        self.journal.unlink()

    def _commit(self, stage, tx, changes, refresh):
        # Publish a plan last and publish the rollback record first. A node
        # refresh may itself read this catalog; it must not hold the reader lock.
        _write(stage / "pending", tx)
        publish(stage / "pending", self.journal)
        try:
            with self._reader:
                for src, dest in changes:
                    publish(src, dest)
                name = tx["name"]
                result = self._describe(name, *self._entries()[name])
            if refresh:
                refresh()
        except BaseException:
            with self._reader:
                self._recover()
            raise
        self.journal.unlink()
        return result

    def _move(self, name, before, after, refresh):
        with self._writer, tempfile.TemporaryDirectory(dir=self.root) as tmp:
            with self._reader:
                entries = self._entries()
                require(_id(name) in entries, "未登记该模型。")
                state, spec = entries[name]
                require(state == before, "模型当前状态不允许此操作，请刷新后再试。")
                if before == "archived":
                    safe_dir(self.models)
                    require(os.path.lexists(self.models / _component(spec["model_file"])),
                            "模型文件已清理或缺失，请使用新标识重新导入。")
                enabled = sum(row[0] == "enabled" for row in entries.values())
                if before == "enabled":
                    require(enabled > 1, "请至少保留一个已上架模型。")
                if after == "enabled":
                    require(enabled < 256, "本机最多支持 256 个已上架计划。")
                src = self._folder(before) / (name + ".json")
                dst = self._folder(after) / src.name
                tx = dict(name=name, action=before, target=after, inode=src.lstat().st_ino)
            if after == "enabled":
                self._verify_runtime(spec["runtime_id"], automatic=spec.get("resource_mode") != "manual")
                with _regular(self.models / _component(spec["model_file"])) as (stream, _):
                    require(_digest(stream) == spec["model_sha256"].lower(), "模型 SHA256 校验失败。")
            return self._commit(Path(tmp), tx, [(src, dst)], refresh)

    def set_enabled(self, name, enabled, refresh=None):
        require(type(enabled) is bool, "上架状态无效。")
        return self._move(name, "disabled" if enabled else "enabled", "enabled" if enabled else "disabled", refresh)

    def set_archived(self, name, archived):
        require(type(archived) is bool, "归档状态无效。")
        return self._move(name, "disabled" if archived else "archived", "archived" if archived else "disabled", None)

    def import_model(self, filename, name, display_name, variant, runtime_id, *, sha256=None,
                     context_tokens=2048, output_tokens=256, refresh=None, progress=None):
        """Copy the single GGUF and share only an installed, reverified runtime."""
        _id(name)
        _id(variant)
        display_name = _display(display_name)
        require(type(context_tokens) is int and type(output_tokens) is int and 512 <= context_tokens <= 32768
                and 1 <= output_tokens <= 2048 and output_tokens < context_tokens, "上下文或输出长度无效。")
        require(sha256 is None or isinstance(sha256, str) and _SHA.fullmatch(sha256), "SHA256 格式无效。")
        safe_dir(self.imports)
        source = self.imports / _source(filename)
        with self._writer, tempfile.TemporaryDirectory(dir=self.root) as tmp:
            stage = Path(tmp)
            with self._reader:
                current = self._entries()
                require(sum(state == "enabled" for state, _ in current.values()) < 256, "已达到计划数量限制。")
                targets = self._import_targets(name)
                require(name not in current and not any(os.path.lexists(path) for path in targets),
                        "模型标识已登记或有关联文件，请换用其他标识。")
            runtime_files = self._verify_runtime(runtime_id)
            try:
                with _regular(source) as (stream, info):
                    metadata = _header(stream, info.st_size)
                    require(not metadata["variant"] or metadata["variant"] == variant.upper(),
                            "量化版本与 GGUF 文件头不符，请检查后重试。")
                    require(shutil.disk_usage(stage).free >= info.st_size + (32 << 20), "磁盘剩余空间不足。")
                    stream.seek(0)
                    with (stage / "model").open("xb") as out:
                        os.fchmod(out.fileno(), 0o600)
                        digest = _digest(stream, out, progress, info.st_size)
                        require(out.tell() == info.st_size and os.fstat(stream.fileno()).st_ctime_ns == info.st_ctime_ns,
                                "导入期间源文件已变化，请重试。")
                        out.flush()
                        os.fsync(out.fileno())
            except OSError:
                raise ValueError("读取或复制模型失败，请核对源文件、权限及剩余空间。") from None
            require(sha256 is None or digest == sha256.lower(), "模型 SHA256 校验失败。")
            plan = dict(schema_version=1, model_id=name, variant_id=metadata["variant"] or variant,
                        model_file=targets[0].name, model_sha256=digest, runtime_id=runtime_id,
                        runtime_files=runtime_files, context_tokens=context_tokens, output_tokens=output_tokens,
                        parallel_slots=1, idle_unload_seconds=600, cpu_threads=4, gpu_layers=999,
                        resource_mode="auto", max_gpus=1, gpu_uuid=self.pin)
            _write(stage / "label", dict(display_name=display_name))
            _write(stage / "plan", plan)
            changes = list(zip([stage / key for key in ("model", "label", "plan")], targets, strict=True))
            tx = dict(name=name, action="import", inodes=[src.lstat().st_ino for src, _ in changes])
            return self._commit(stage, tx, changes, refresh)
