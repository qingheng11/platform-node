"""Project a management release and approved execution settings into one scheduler recipe."""

import argparse
import json
import os
from pathlib import Path
import re
from urllib.parse import urlsplit


def source(record):
    url = record["download_url"]
    parts = urlsplit(url)
    if parts.scheme != "https" or not parts.hostname or parts.username or parts.password or parts.fragment:
        raise ValueError("expected an approved HTTPS download_url")
    digest = record["sha256"]
    size = record["size_bytes"]
    if not re.fullmatch(r"[a-f0-9]{64}", digest) or type(size) is not int or size <= 0:
        raise ValueError("invalid release digest or size")
    return {"sha256": digest, "size_bytes": size, "url": url}


def project(plan, release):
    selection = release["selection"]
    if ((selection["model_id"], selection["model_variant_id"]) != (plan["model_id"], plan["variant_id"])
            or selection["operating_system"].upper() != "LINUX"
            or selection["architecture"] != "x86_64"):
        raise ValueError("release does not match the requested Linux model variant")
    if plan.get("online_experience"):
        if selection["environment_version_id"] != plan["online_experience"]["environment_version_id"]:
            raise ValueError("execution profile targets a different environment")
    model = source(release["model"])
    if model["sha256"] != plan["model_sha256"]:
        raise ValueError("release model digest differs from execution settings")
    archives, runtime = {}, {}
    for name in ("runtime", "runner"):
        package = release.get(name)
        if not package:
            continue
        matched = {}
        for member in package["files"]:
            if member.get("file_type", "REGULAR").upper() != "REGULAR":
                continue
            path = member["path"]
            if any(part in ("", ".", "..") for part in path.split("/")) or "\\" in path:
                raise ValueError("unsafe release member")
            filename = path.rsplit("/", 1)[-1]
            if filename in runtime or plan["runtime_files"].get(filename) != member["sha256"]:
                continue
            if filename in matched or type(member["size_bytes"]) is not int or member["size_bytes"] <= 0:
                raise ValueError("duplicate member or invalid member size")
            matched[filename] = {"archive": name, "member": path,
                                 "sha256": member["sha256"], "size_bytes": member["size_bytes"]}
        if matched:
            fmt = package["format"].lower().replace("tar_gz", "tar.gz")
            if fmt not in ("zip", "tar.gz"):
                raise ValueError("unsupported runtime archive format")
            archives[name] = {**source(package), "format": fmt}
            runtime.update(matched)
    if set(runtime) != set(plan["runtime_files"]):
        raise ValueError("published archives do not cover the complete pinned runtime")
    recipe = {"schema_version": 1, "model": model, "plan": plan, "archives": archives, "runtime_files": runtime}
    if "mtls_origin" in release:
        origin = urlsplit(release["mtls_origin"])
        for asset in [model, *archives.values()]:
            parsed = urlsplit(asset["url"])
            if parsed.scheme != origin.scheme or parsed.netloc != origin.netloc or origin.path not in ("", "/") or origin.query or origin.fragment:
                raise ValueError("mTLS artifact origin mismatch")
        recipe["mtls_origin"] = release["mtls_origin"]
    return recipe


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--plan", type=Path, required=True, help="approved model/runner configuration")
    parser.add_argument("--release", type=Path, required=True, help="trusted management release export with download_url fields")
    parser.add_argument("--output", type=Path, required=True, help="new private scheduler source manifest")
    args = parser.parse_args()
    recipe = project(json.loads(args.plan.read_text(encoding="utf-8-sig")), json.loads(args.release.read_text(encoding="utf-8-sig")))
    os.umask(0o077)
    with args.output.open("x", encoding="utf-8") as f:
        f.write(json.dumps(recipe, indent=2) + "\n")
    print("Prepared", len(recipe["runtime_files"]), "verified runtime member bindings")


if __name__ == "__main__":
    main()
