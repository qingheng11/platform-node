"""Package locally built scheduler and node binaries for Linux x86_64."""

import argparse
import gzip
import hashlib
import io
import json
from pathlib import Path
import re
import subprocess
import tarfile
import tempfile


HERE = Path(__file__).resolve().parent
TEMPLATES = HERE / "service-packages"
ROOT = HERE.parents[1]
PACKAGE_FILES = {
    "node": ("node.example.json", "compute-node.service", "compute-node-connect.service"),
    "scheduler": ("scheduler.example.json", "gateway.example.json",
                  "compute-scheduler.service", "compute-experience-gateway.service"),
}


def workspace_versions():
    """Read each package version through Cargo, without resolving remote dependencies."""
    manifest = subprocess.check_output(
        ["cargo", "metadata", "--format-version=1", "--no-deps", "--locked", "--offline"],
        cwd=ROOT,
    )
    return {p["name"]: p["version"] for p in json.loads(manifest)["packages"]}


def checked_bytes(path):
    checksum, name = Path(str(path) + ".sha256").read_text(encoding="ascii").split(maxsplit=1)
    if name.strip().lstrip("*") != path.name:
        raise ValueError(f"checksum lists a different file: {path.name}")
    content = path.read_bytes()
    if hashlib.sha256(content).hexdigest() != checksum.lower():
        raise ValueError(f"checksum mismatch: {path.name}")
    return content


def make_archive(target, package_dir, files):
    with target.open("xb") as output:
        with gzip.GzipFile(filename="", fileobj=output, mode="wb", mtime=0) as compressed:
            with tarfile.open(fileobj=compressed, mode="w") as archive:
                directory = tarfile.TarInfo(package_dir)
                directory.type = tarfile.DIRTYPE
                directory.mode = 0o755
                archive.addfile(directory)
                for name, (content, mode) in sorted(files.items()):
                    member = tarfile.TarInfo(f"{package_dir}/{name}")
                    member.mode = mode
                    member.size = len(content)
                    archive.addfile(member, io.BytesIO(content))


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    scheduler_source = parser.add_mutually_exclusive_group(required=True)
    scheduler_source.add_argument("--scheduler-binary", type=Path)
    scheduler_source.add_argument("--scheduler-bundle", type=Path)
    scheduler_source.add_argument("--node-only", action="store_true")
    parser.add_argument("--node-binary", type=Path)
    parser.add_argument("--scheduler-only", action="store_true")
    parser.add_argument("--output", type=Path, required=True)
    parser.add_argument("--date", required=True, help="YYYYMMDD")
    args = parser.parse_args()
    if not re.fullmatch(r"\d{8}", args.date):
        parser.error("--date must be YYYYMMDD")

    if args.scheduler_only and (args.node_only or args.node_binary):
        parser.error("--scheduler-only cannot be combined with a node package")
    if not args.scheduler_only and args.node_binary is None:
        parser.error("--node-binary is required unless --scheduler-only is used")

    versions = workspace_versions()
    packages = []
    if not args.node_only:
        path = args.scheduler_binary or args.scheduler_bundle
        source = checked_bytes(path)
        scheduler = source
        if args.scheduler_bundle:
            with tarfile.open(fileobj=io.BytesIO(source), mode="r:gz") as bundle:
                member = bundle.getmember("compute-scheduler")
                if not member.isfile():
                    raise ValueError("expected a regular compute-scheduler archive member")
                with bundle.extractfile(member) as binary:
                    scheduler = binary.read()
        packages.append(("scheduler", scheduler, path.name, source))
    if not args.scheduler_only:
        node = checked_bytes(args.node_binary)
        packages.append(("node", node, args.node_binary.name, node))
    args.output.mkdir(parents=True, exist_ok=True)
    with tempfile.TemporaryDirectory(dir=args.output, prefix=".packages-") as scratch:
        staged = Path(scratch)
        for role, binary, source_name, source in packages:
            if binary[:6] != b"\x7fELF\x02\x01" or binary[18:20] != b"\x3e\x00":
                raise ValueError(f"{role} is not an x86_64 Linux ELF binary")
            program = f"compute-{role}"
            version = versions[program]
            package_dir = f"{program}-{version}"
            archive_name = f"{package_dir}-linux-x86_64-{args.date}.tar.gz"
            files = {program: (binary, 0o755), "install.sh": ((TEMPLATES / "install.sh").read_bytes(), 0o755)}
            files["cli.py"] = ((TEMPLATES / "cli.py").read_bytes(), 0o644)
            files["LICENSE"] = ((ROOT / "LICENSE").read_bytes(), 0o644)
            if role == "node":
                notice = "dsh-loop-detector-LICENSE.txt"
                files[f"licenses/{notice}"] = (
                    (ROOT / "docs/platform-node/third-party" / notice).read_bytes(), 0o644,
                )
            for filename in ("README.txt", *PACKAGE_FILES[role]):
                path = TEMPLATES / role / filename
                name = f"systemd/{path.name}" if path.suffix == ".service" else path.name
                files[name] = (path.read_bytes(), 0o644)
            if role == "scheduler":
                files["remote-test-certs.sh"] = ((HERE / "remote-test-certs.sh").read_bytes(), 0o755)
                files["publish-model-source.py"] = ((HERE / "publish-model-source.py").read_bytes(), 0o644)
            info = {
                "program": program,
                "package_version": version,
                "date": args.date,
                "binary_sha256": hashlib.sha256(binary).hexdigest(),
                "source": source_name,
                "source_sha256": hashlib.sha256(source).hexdigest(),
            }
            files["BUILD-INFO.json"] = ((json.dumps(info, indent=2) + "\n").encode(), 0o644)
            target = staged / archive_name
            make_archive(target, package_dir, files)
            checksum = hashlib.sha256(target.read_bytes()).hexdigest()
            (staged / (archive_name + ".sha256")).write_bytes(f"{checksum}  {archive_name}\n".encode("ascii"))
        for file in sorted(staged.iterdir()):
            if (args.output / file.name).exists():
                raise FileExistsError(args.output / file.name)
        for file in sorted(staged.iterdir()):
            file.rename(args.output / file.name)
            print(args.output / file.name)


if __name__ == "__main__":
    main()
