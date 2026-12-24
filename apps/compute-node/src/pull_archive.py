# Embedded by pull.rs. Only the parent chooses input and precreated output paths.
import resource
resource.setrlimit(resource.RLIMIT_AS, (384 << 20, 384 << 20))
resource.setrlimit(resource.RLIMIT_CORE, (0, 0))

import gzip
import json
import os
import stat
import sys
import tarfile
import zipfile


def copy_member(reader, item):
    remaining = item["size"]
    fd = os.open(item["output"], os.O_WRONLY | os.O_NOFOLLOW | os.O_NONBLOCK)
    with os.fdopen(fd, "wb") as out:
        st = os.fstat(fd)
        if not stat.S_ISREG(st.st_mode) or st.st_uid != os.geteuid() or st.st_nlink != 1 or st.st_size != 0:
            raise ValueError()
        while remaining:
            data = reader.read(min(remaining, 256 << 10))
            if not data:
                raise ValueError()
            out.write(data)
            remaining -= len(data)
        if reader.read(1):
            raise ValueError()


class BoundedReader:
    def __init__(self, file, limit):
        self.file, self.left = file, limit

    def read(self, size):
        data = self.file.read(min(size, self.left + 1))
        self.left -= len(data)
        if self.left < 0:
            raise ValueError()
        return data


def extract(request):
    wanted = {item["member"]: item for item in request["items"]}
    seen = set()
    def pick(name, size):
        name = name.removeprefix("./")
        item = wanted.get(name)
        if item is None:
            return None
        if name in seen or size != item["size"]:
            raise ValueError()
        seen.add(name)
        return item

    if request["format"] == "zip":
        with zipfile.ZipFile(request["path"]) as archive:
            if len(archive.infolist()) > 8192:
                raise ValueError()
            for member in archive.infolist():
                item = pick(member.orig_filename, member.file_size)
                if item is None:
                    continue
                mode = stat.S_IFMT(member.external_attr >> 16)
                if (member.is_dir() or mode not in (0, stat.S_IFREG) or member.flag_bits & 1
                        or member.compress_type not in (zipfile.ZIP_STORED, zipfile.ZIP_DEFLATED)):
                    raise ValueError()
                with archive.open(member) as src:
                    copy_member(src, item)
    else:
        # Stream TARs, including skipped content, within a finite expansion budget.
        limit = sum(item["size"] for item in wanted.values()) + (512 << 20)
        with gzip.open(request["path"], "rb") as gz:
            with tarfile.open(fileobj=BoundedReader(gz, limit), mode="r|") as archive:
                for index, member in enumerate(archive):
                    if index >= 8192:
                        raise ValueError()
                    item = pick(member.name, member.size)
                    if item is not None:
                        if not member.isreg() or member.sparse is not None:
                            raise ValueError()
                        with archive.extractfile(member) as src:
                            copy_member(src, item)
    if seen != wanted.keys():
        raise ValueError()


try:
    extract(json.loads(sys.stdin.buffer.read(256 * 1024 + 1)))
except Exception:
    sys.exit(1)
