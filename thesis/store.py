"""Local account, task and audit storage. The containing directory is private.

One connection per Store. A short transaction holds the connection lock and
BEGIN IMMEDIATE serializes changes across processes. Password work happens
outside the transaction, with the original account rechecked before commit.
"""
from contextlib import contextmanager
from datetime import datetime, timezone, timedelta
import hashlib
import json
import os
from pathlib import Path
import re
import secrets
import sqlite3
import stat
from threading import BoundedSemaphore, RLock
import time


VERSION = 1
SESSION_SECONDS = 3600
NAME = re.compile(r"[a-z][a-z0-9_-]{2,31}")
MODEL = re.compile(r"[a-zA-Z0-9][a-zA-Z0-9_.-]{0,47}")
POLICIES = ("cost", "fifo", "warm")
ACTIVE = ("queued", "running", "cancelling")
FINISHED = ("succeeded", "failed", "cancelled", "expired", "unknown", "interrupted")
METRICS = ("wait_ms", "total_ms", "load_ms", "generation_ms", "input_tokens", "output_tokens")
SAMPLE_PERIOD_MS = 5_000
SAMPLE_WINDOW_MS = 24 * 60 * 60 * 1_000
MODEL_ACTIONS = ("model.prewarm", "model.unload", "model.import", "model.enable",
                 "model.disable", "model.archive", "model.restore", "model.edit",
                 "model.download", "model.cancel_download", "model.purge")
_HASH_SLOTS = BoundedSemaphore(2)
_DB_ERROR = "本机数据库不可用，请检查数据目录权限、可用空间及数据库版本。"
_LOGIN_ERROR = "账号或密码错误，或账号已停用。"

_SCHEMA = (
    """CREATE TABLE users (
        user TEXT PRIMARY KEY NOT NULL, salt BLOB NOT NULL, verifier BLOB NOT NULL,
        admin INTEGER NOT NULL, enabled INTEGER NOT NULL, must_change INTEGER NOT NULL,
        created_at TEXT NOT NULL
    )""",
    """CREATE TABLE sessions (
        digest BLOB PRIMARY KEY NOT NULL, user TEXT NOT NULL UNIQUE REFERENCES users(user),
        expires INTEGER NOT NULL
    )""",
    """CREATE TABLE audit (
        actor TEXT NOT NULL, action TEXT NOT NULL, target TEXT NOT NULL, created_at TEXT NOT NULL
    )""",
    """CREATE TABLE settings (key TEXT PRIMARY KEY NOT NULL, value TEXT NOT NULL)""",
    """INSERT INTO settings VALUES ('policy','cost')""",
    """CREATE TABLE tasks (
        seq INTEGER PRIMARY KEY, id TEXT UNIQUE NOT NULL, user TEXT NOT NULL REFERENCES users(user),
        model TEXT NOT NULL, kind TEXT NOT NULL, policy TEXT NOT NULL,
        state TEXT NOT NULL, reason TEXT, prompt TEXT, answer TEXT, warm INTEGER,
        wait_ms INTEGER, total_ms INTEGER, load_ms INTEGER, generation_ms INTEGER,
        input_tokens INTEGER, output_tokens INTEGER, created_at TEXT NOT NULL
    )""",
    "CREATE INDEX tasks_by_user ON tasks(user,seq DESC)",
)

# Additive tables only. Existing v1 databases and the previous service remain
# usable without rewriting the user, session, audit or task tables.
_MEASUREMENTS = (
    """CREATE TABLE IF NOT EXISTS task_events (
        task_id TEXT PRIMARY KEY REFERENCES tasks(id), events TEXT NOT NULL
    )""",
    """CREATE TABLE IF NOT EXISTS daily_limits (
        user TEXT PRIMARY KEY REFERENCES users(user), daily_limit INTEGER NOT NULL
    )""",
    "CREATE INDEX IF NOT EXISTS daily_tasks ON tasks(user,kind,created_at)",
    "CREATE INDEX IF NOT EXISTS tasks_by_time ON tasks(created_at)",
    """CREATE TABLE IF NOT EXISTS gpu_samples (
        at_ms INTEGER PRIMARY KEY, used_mib INTEGER NOT NULL, total_mib INTEGER NOT NULL
    )""",
    """CREATE TABLE IF NOT EXISTS model_evictions (
        task_id TEXT NOT NULL REFERENCES tasks(id), model TEXT NOT NULL,
        policy TEXT NOT NULL, created_at TEXT NOT NULL
    )""",
    "CREATE INDEX IF NOT EXISTS evictions_by_task ON model_evictions(task_id)",
)


def _utc():
    return datetime.now(timezone.utc).isoformat(timespec="milliseconds").replace("+00:00", "Z")


def _day(at):
    start = datetime.fromisoformat(at.replace("Z", "+00:00")).astimezone(
        timezone(timedelta(hours=8))).replace(hour=0, minute=0, second=0, microsecond=0)
    return tuple(dt.astimezone(timezone.utc).isoformat(timespec="milliseconds").replace("+00:00", "Z")
                 for dt in (start, start + timedelta(days=1)))


def _quota(db, user, at):
    row = db.execute("SELECT daily_limit FROM daily_limits WHERE user=?", (user,)).fetchone()
    used = db.execute("""SELECT count(*) FROM tasks WHERE user=? AND kind='infer'
                         AND created_at>=? AND created_at<?""", (user, *_day(at))).fetchone()[0]
    return dict(daily_limit=row[0] if row else 0, used=used)


def task_events(db, task_id):
    row = db.execute("SELECT events FROM task_events WHERE task_id=?", (task_id,)).fetchone()
    return json.loads(row[0]) if row else []


def _private_path(path):
    path = Path(path).expanduser().absolute()
    if ".." in path.parts or not path.name:
        raise ValueError("数据库路径无效。")
    for directory in reversed(path.parents):
        try:
            parent = directory.lstat()
        except FileNotFoundError:
            directory.mkdir(mode=0o700, exist_ok=True)
            parent = directory.lstat()
        if not stat.S_ISDIR(parent.st_mode) or getattr(parent, "st_reparse_tag", 0):
            raise ValueError("数据库目录不可为链接。")
        if os.name == "posix":
            sticky = parent.st_uid == 0 and parent.st_mode & stat.S_ISVTX
            if (parent.st_uid not in (0, os.geteuid()) or (parent.st_mode & 0o022 and not sticky)
                    or (directory == path.parent and (parent.st_uid != os.geteuid() or parent.st_mode & 0o077))):
                raise ValueError("请将数据库放在当前用户独占的目录中，Linux 目录权限应为 0700。")
    # Create the file with restricted permissions before SQLite or the WAL
    # opens it. Never change permissions on someone else's existing files.
    try:
        fd = os.open(path, os.O_CREAT | os.O_EXCL | os.O_WRONLY, 0o600)
    except FileExistsError:
        pass
    else:
        os.close(fd)
    for suffix in ("", "-wal", "-shm", "-journal"):
        try:
            entry = path.with_name(path.name + suffix).lstat()
        except FileNotFoundError:
            if suffix:
                continue
            raise
        if (not stat.S_ISREG(entry.st_mode) or entry.st_nlink != 1
                or (os.name == "posix" and (entry.st_uid != os.geteuid() or entry.st_mode & 0o077))):
            raise ValueError("数据库文件不可为链接或与其他用户共享，Linux 文件权限应为 0600。")
    return path


def _name(user):
    if not isinstance(user, str) or not NAME.fullmatch(user):
        raise ValueError("账号为 3–32 位，以小写字母开头，可用小写字母、数字、下划线和短横线。")


def _password(password):
    if (not isinstance(password, str) or not 12 <= len(password) <= 128
            or not password.strip() or "\0" in password):
        raise ValueError("密码需为 12–128 个字符，不能全为空白。")
    try:
        return password.encode()
    except UnicodeError:
        raise ValueError("密码含无效字符。") from None


def _derive(password, salt):
    # Hash parameters are part of schema version 1. Bound simultaneous memory
    # use rather than running one 32 MiB allocation per HTTP worker.
    plain = _password(password)
    with _HASH_SLOTS:
        try:
            return hashlib.scrypt(plain, salt=salt, n=32768, r=8, p=3,
                                  maxmem=64 * 1024 * 1024, dklen=32)
        except (ValueError, MemoryError, AttributeError):
            raise ValueError("本机暂时无法完成密码验证。") from None


def _digest(token):
    if not isinstance(token, str) or not re.fullmatch(r"[a-zA-Z0-9_-]{43}", token):
        return None
    return hashlib.sha256(token.encode("ascii")).digest()


def _public(row):
    return {"user": row["user"], "admin": bool(row["admin"]),
            "must_change": bool(row["must_change"]), "enabled": bool(row["enabled"]),
            "created_at": row["created_at"]}


def _account(db, user):
    _name(user)
    row = db.execute("SELECT * FROM users WHERE user=?", (user,)).fetchone()
    if not row:
        raise ValueError("用户不存在。")
    return row


def _admin(db, actor):
    row = _account(db, actor)
    if not row["admin"] or not row["enabled"] or row["must_change"]:
        raise ValueError("需要已启用且完成密码设置的管理员账号。")


def _record(db, actor, action, target):
    db.execute("INSERT INTO audit(actor,action,target,created_at) VALUES(?,?,?,?)",
               (actor, action, target, _utc()))


def _page(limit, offset=0):
    if (type(limit) is not int or not 1 <= limit <= 1000
            or type(offset) is not int or not 0 <= offset < 2**63):
        raise ValueError("分页范围无效。")


class Store:
    def __init__(self, path: Path):
        self._lock = RLock()
        self._db = None
        self._last_gpu_ms = None
        try:
            db = sqlite3.connect(_private_path(path), timeout=5, check_same_thread=False,
                                 isolation_level=None)
            self._db = db
            db.row_factory = sqlite3.Row
            db.execute("PRAGMA foreign_keys=ON")
            db.execute("PRAGMA trusted_schema=OFF")
            with self._tx(write=True):
                version = db.execute("PRAGMA user_version").fetchone()[0]
                if version == 0 and not db.execute("SELECT 1 FROM sqlite_master LIMIT 1").fetchone():
                    for statement in _SCHEMA:
                        db.execute(statement)
                    db.execute("PRAGMA user_version=1")
                elif version != VERSION:
                    raise ValueError("不兼容的数据库版本，请检查数据目录。")
                for statement in _MEASUREMENTS:
                    db.execute(statement)
                self._last_gpu_ms = db.execute("SELECT max(at_ms) FROM gpu_samples").fetchone()[0]
            if db.execute("PRAGMA journal_mode=WAL").fetchone()[0] != "wal":
                raise ValueError("无法启用数据库 WAL 模式。")
        except (sqlite3.Error, OSError, OverflowError, RuntimeError):
            self.close()
            raise ValueError(_DB_ERROR) from None
        except ValueError:
            self.close()
            raise

    @contextmanager
    def _tx(self, write=False):
        with self._lock:
            if self._db is None:
                raise ValueError("数据库已关闭。")
            try:
                with self._db as db:
                    db.execute("BEGIN IMMEDIATE" if write else "BEGIN")
                    yield db
            except (sqlite3.Error, OverflowError, UnicodeError):
                raise ValueError(_DB_ERROR) from None

    def close(self):
        with self._lock:
            if self._db is not None:
                try:
                    self._db.close()
                except sqlite3.Error:
                    raise ValueError(_DB_ERROR) from None
                finally:
                    self._db = None

    def has_users(self):
        with self._tx() as db:
            return db.execute("SELECT 1 FROM users LIMIT 1").fetchone() is not None

    def bootstrap(self, user, password):
        self._insert(None, user, password, True)

    def create_user(self, actor, user, password, admin=False):
        _name(actor)
        self._insert(actor, user, password, admin)

    def _insert(self, actor, user, password, admin):
        _name(user)
        if type(admin) is not bool:
            raise ValueError("用户角色无效。")
        salt = secrets.token_bytes(16)
        verifier = _derive(password, salt)
        with self._tx(write=True) as db:
            if actor is None:
                if db.execute("SELECT 1 FROM users LIMIT 1").fetchone():
                    raise ValueError("系统已初始化，请使用管理员账号管理用户。")
            else:
                _admin(db, actor)
            if db.execute("SELECT 1 FROM users WHERE user=?", (user,)).fetchone():
                raise ValueError("该账号已存在。")
            db.execute("""INSERT INTO users(user,salt,verifier,admin,enabled,must_change,created_at)
                          VALUES(?,?,?,?,1,?,?)""",
                       (user, salt, verifier, admin, actor is not None, _utc()))
            _record(db, actor or user, "user.create" if actor else "system.bootstrap", user)

    def _verify(self, user, password):
        if not isinstance(user, str) or not NAME.fullmatch(user):
            raise ValueError(_LOGIN_ERROR)
        with self._tx() as db:
            row = db.execute("SELECT * FROM users WHERE user=?", (user,)).fetchone()
        try:
            actual = _derive(password, row["salt"] if row else bytes(16))
        except ValueError:
            raise ValueError(_LOGIN_ERROR) from None
        matched = secrets.compare_digest(actual, row["verifier"] if row else bytes(32))
        if not matched or not row or not row["enabled"]:
            raise ValueError(_LOGIN_ERROR)
        return row

    def login(self, user, password):
        account = self._verify(user, password)
        token = secrets.token_urlsafe(32)
        with self._tx(write=True) as db:
            if _account(db, user) != account:
                raise ValueError(_LOGIN_ERROR)
            now = int(time.time())
            db.execute("DELETE FROM sessions WHERE user=? OR expires<=?", (user, now))
            db.execute("INSERT INTO sessions(digest,user,expires) VALUES(?,?,?)",
                       (_digest(token), user, now + SESSION_SECONDS))
            _record(db, user, "auth.login", user)
        return token

    def session(self, token):
        digest = _digest(token)
        if digest is None:
            return None
        with self._tx() as db:
            row = db.execute("""SELECT u.* FROM users u JOIN sessions s ON u.user=s.user
                                WHERE s.digest=? AND s.expires>? AND u.enabled=1""",
                             (digest, int(time.time()))).fetchone()
            return _public(row) if row else None

    def logout(self, token):
        digest = _digest(token)
        if digest is None:
            return
        with self._tx(write=True) as db:
            row = db.execute("SELECT user FROM sessions WHERE digest=?", (digest,)).fetchone()
            if row:
                db.execute("DELETE FROM sessions WHERE digest=?", (digest,))
                _record(db, row["user"], "auth.logout", row["user"])

    def change_password(self, user, current_password, new_password):
        account = self._verify(user, current_password)
        if secrets.compare_digest(_password(current_password), _password(new_password)):
            raise ValueError("新密码不能与当前密码相同。")
        salt = secrets.token_bytes(16)
        verifier = _derive(new_password, salt)
        with self._tx(write=True) as db:
            if _account(db, user) != account:
                raise ValueError("账号已发生变化，请重新登录。")
            db.execute("UPDATE users SET salt=?,verifier=?,must_change=0 WHERE user=?",
                       (salt, verifier, user))
            db.execute("DELETE FROM sessions WHERE user=?", (user,))
            _record(db, user, "user.change_password", user)

    def list_users(self, with_quota=False):
        with self._tx() as db:
            users = [_public(row) for row in db.execute("SELECT * FROM users ORDER BY rowid")]
            if with_quota:
                now = _utc()
                for account in users:
                    account.update(_quota(db, account["user"], now))
            return users

    def quota(self, user):
        with self._tx() as db:
            _account(db, user)
            return _quota(db, user, _utc())

    def set_quota(self, actor, user, value):
        if actor == user or type(value) is not int or not 0 <= value <= 10000:
            raise ValueError("仅能为其他用户设置每日额度，范围 0 至 10000，0 表示不限。")
        with self._tx(write=True) as db:
            _admin(db, actor)
            _account(db, user)
            db.execute("INSERT OR REPLACE INTO daily_limits VALUES(?,?)", (user, value))
            _record(db, actor, "user.quota", f"{user} · {value}")

    def scheduler_settings(self):
        with self._tx() as db:
            row = db.execute("SELECT value FROM settings WHERE key='scheduler'").fetchone()
            return json.loads(row[0]) if row else None

    def save_settings(self, actor, values):
        with self._tx(write=True) as db:
            _admin(db, actor)
            db.execute("INSERT OR REPLACE INTO settings VALUES('scheduler',?)", (json.dumps(values),))
            _record(db, actor, "settings.set",
                    f"排队 {values['timeout_s']}s · 保护 {values['max_wait']}s · 空闲 {values['idle_s']}s · "
                    f"预留 {values['reserve_mib']} MiB · 预算 {values['budget_mib']} MiB")

    def idle_release(self, model):
        with self._tx(write=True) as db:
            _record(db, "system", "model.idle_release", model)

    def role(self, user):
        if not isinstance(user, str) or not NAME.fullmatch(user):
            return None
        with self._tx() as db:
            row = db.execute("""SELECT admin FROM users
                                WHERE user=? AND enabled=1 AND must_change=0""", (user,)).fetchone()
            if not row:
                return None
            return "admin" if row["admin"] else "member"

    def update_user(self, actor, user, **kwargs):
        if len(kwargs) != 1 or not set(kwargs) <= {"enabled", "password", "admin"}:
            raise ValueError("每次只能修改用户的一项设置。")
        if actor == user:
            raise ValueError("不能管理自己的账号，请使用个人改密功能。")
        key, value = next(iter(kwargs.items()))
        if key == "password":
            salt = secrets.token_bytes(16)
            verifier = _derive(value, salt)
        elif type(value) is not bool:
            raise ValueError("账号状态和角色必须为布尔值。")
        with self._tx(write=True) as db:
            _admin(db, actor)
            row = _account(db, user)
            if key == "password":
                db.execute("UPDATE users SET salt=?,verifier=?,must_change=1 WHERE user=?",
                           (salt, verifier, user))
                action = "user.reset_password"
            else:
                if row["admin"] and row["enabled"] and not value:
                    others = db.execute("""SELECT 1 FROM users WHERE user<>? AND admin=1
                                           AND enabled=1 AND must_change=0 LIMIT 1""", (user,))
                    if not others.fetchone():
                        raise ValueError("必须保留一名可用管理员。")
                if key == "admin":
                    db.execute("UPDATE users SET admin=? WHERE user=?", (value, user))
                    action = "user.promote" if value else "user.demote"
                else:
                    db.execute("UPDATE users SET enabled=? WHERE user=?", (value, user))
                    action = "user.enable" if value else "user.disable"
            db.execute("DELETE FROM sessions WHERE user=?", (user,))
            _record(db, actor, action, user)

    def policy(self):
        with self._tx() as db:
            row = db.execute("SELECT value FROM settings WHERE key='policy'").fetchone()
            if not row or row[0] not in POLICIES:
                raise ValueError(_DB_ERROR)
            return row[0]

    def set_policy(self, actor, policy):
        if policy not in POLICIES:
            raise ValueError("未知调度策略。")
        with self._tx(write=True) as db:
            _admin(db, actor)
            db.execute("UPDATE settings SET value=? WHERE key='policy'", (policy,))
            _record(db, actor, "policy.set", policy)

    def log(self, actor, action, target):
        if (action not in MODEL_ACTIONS or not isinstance(target, str)
                or not MODEL.fullmatch(target)):
            raise ValueError("管理操作或目标无效。")
        with self._tx(write=True) as db:
            _admin(db, actor)
            _record(db, actor, action, target)

    @contextmanager
    def admin_read(self, actor):
        """Recheck the role in the same snapshot as the global measurements."""
        with self._tx() as db:
            _admin(db, actor)
            yield db

    def sample_gpu(self, gpu):
        """Best effort: telemetry failures must not stop the dispatch thread."""
        if not isinstance(gpu, dict):
            return False
        free, total = gpu.get("free_mib"), gpu.get("total_mib")
        if type(free) is not int or type(total) is not int or not 0 <= free <= total or not total:
            return False
        with self._lock:
            now = int(time.time() * 1000)
            if self._last_gpu_ms is not None and 0 <= now - self._last_gpu_ms < SAMPLE_PERIOD_MS:
                return False
            try:
                with self._tx(write=True) as db:
                    db.execute("DELETE FROM gpu_samples WHERE at_ms < ?", (now - SAMPLE_WINDOW_MS,))
                    db.execute("INSERT OR IGNORE INTO gpu_samples VALUES(?,?,?)", (now, total - free, total))
                self._last_gpu_ms = now
                return True
            except ValueError:
                return False

    def eviction(self, model, policy, task_id):
        """Record each confirmed automatic release against its triggering task."""
        if not isinstance(model, str) or not MODEL.fullmatch(model) or policy not in POLICIES:
            return False
        try:
            with self._tx(write=True) as db:
                cursor = db.execute("""INSERT INTO model_evictions(task_id,model,policy,created_at)
                    SELECT id,?,policy,? FROM tasks WHERE id=? AND policy=?""",
                                    (model, _utc(), task_id, policy))
                return cursor.rowcount == 1
        except ValueError:
            return False

    def audit(self, limit=100):
        _page(limit)
        with self._tx() as db:
            return [dict(row) for row in db.execute(
                "SELECT actor,action,target,created_at FROM audit ORDER BY rowid DESC LIMIT ?", (limit,))]

    def save_task(self, user, view, prompt=None):
        _name(user)
        if (not isinstance(view, dict) or not isinstance(view.get("id"), str)
                or not re.fullmatch(r"[A-Za-z0-9_-]{1,128}", view["id"])
                or not isinstance(view.get("model"), str) or not MODEL.fullmatch(view["model"])
                or view.get("state") not in ACTIVE + FINISHED
                or view.get("kind") not in ("infer", "unload", "prewarm")
                or view.get("policy") not in POLICIES
                or (view.get("warm") is not None and type(view["warm"]) is not bool)
                or any(v is not None and not isinstance(v, str)
                       for v in (prompt, view.get("answer"), view.get("reason")))):
            raise ValueError("任务记录格式无效。")
        values = [view.get(key) for key in METRICS]
        if any(v is not None and (type(v) is not int or not 0 <= v < 2**63) for v in values):
            raise ValueError("任务计数或时长无效。")
        with self._tx(write=True) as db:
            _account(db, user)
            old = db.execute("SELECT user,model,kind,policy,state FROM tasks WHERE id=?",
                             (view["id"],)).fetchone()
            if old:
                if tuple(old)[:4] != (user, view["model"], view["kind"], view["policy"]):
                    raise ValueError("任务编号已关联其他请求。")
                if old["state"] in FINISHED:
                    return  # A late worker or stale snapshot cannot resurrect a finished job.
            now = _utc()
            if not old and view["kind"] == "infer":
                quota = _quota(db, user, now)
                if quota["daily_limit"] and quota["used"] >= quota["daily_limit"]:
                    raise ValueError("今日推理提交额度已用完，北京时间次日零点重置。")
            db.execute("""INSERT INTO tasks
                        (id,user,model,kind,policy,state,reason,prompt,answer,warm,wait_ms,total_ms,
                         load_ms,generation_ms,input_tokens,output_tokens,created_at)
                        VALUES(?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?)
                        ON CONFLICT(id) DO UPDATE SET state=excluded.state, reason=excluded.reason,
                            prompt=coalesce(tasks.prompt,excluded.prompt), answer=excluded.answer,
                            warm=excluded.warm, wait_ms=excluded.wait_ms, total_ms=excluded.total_ms,
                            load_ms=excluded.load_ms, generation_ms=excluded.generation_ms,
                            input_tokens=excluded.input_tokens, output_tokens=excluded.output_tokens""",
                       (view["id"], user, view["model"], view["kind"], view["policy"], view["state"],
                        view.get("reason"), prompt, view.get("answer"), view.get("warm"), *values, now))
            if view.get("events"):
                db.execute("INSERT OR REPLACE INTO task_events VALUES(?,?)",
                           (view["id"], json.dumps(view["events"], ensure_ascii=False)))

    def history(self, user, limit=50, offset=0):
        _page(limit, offset)
        with self._tx() as db:
            _account(db, user)
            total = db.execute("SELECT count(*) FROM tasks WHERE user=?", (user,)).fetchone()[0]
            items = []
            for row in db.execute("""SELECT id,model,kind,policy,state,reason,prompt,answer,warm,
                                     wait_ms,total_ms,load_ms,generation_ms,input_tokens,output_tokens,
                                     created_at FROM tasks WHERE user=? ORDER BY seq DESC LIMIT ? OFFSET ?""",
                                  (user, limit, offset)):
                item = dict(row)
                events = task_events(db, row["id"])
                if events:
                    item["events"] = events
                if item["warm"] is not None:
                    item["warm"] = bool(item["warm"])
                items.append(item)
            return {"items": items, "total": total}

    def stats(self, user):
        with self._tx() as db:
            _account(db, user)
            row = db.execute("""SELECT count(*) FILTER(WHERE state='succeeded') AS completed,
                    count(*) FILTER(WHERE state IN ('failed','expired','unknown','interrupted')) AS failed,
                    count(*) FILTER(WHERE state='cancelled') AS cancelled,
                    coalesce(sum(input_tokens) FILTER(WHERE state='succeeded'),0) AS input_tokens,
                    coalesce(sum(output_tokens) FILTER(WHERE state='succeeded'),0) AS output_tokens,
                    round(avg(wait_ms) FILTER(WHERE state='succeeded'),2) AS avg_wait_ms
                    FROM tasks WHERE user=? AND kind='infer'""", (user,)).fetchone()
            return dict(row)

    def policy_stats(self, user):
        """Aggregate all of this user's inference history, independent of paging.

        Only completed tasks contribute timing and reuse observations. A NULL
        measurement is excluded from that metric, while a recorded zero counts.
        """
        with self._tx() as db:
            _account(db, user)
            return [dict(row) for row in db.execute("""
                WITH policies(pos, policy) AS (VALUES (1,'fifo'), (2,'warm'), (3,'cost'))
                SELECT p.policy,
                    count(*) FILTER(WHERE state='succeeded') AS completed,
                    count(*) FILTER(WHERE state IN ('failed','expired','unknown','interrupted')) AS failed,
                    count(*) FILTER(WHERE state='cancelled') AS cancelled,
                    round(avg(wait_ms) FILTER(WHERE state='succeeded'),2) AS avg_wait_ms,
                    round(avg(total_ms) FILTER(WHERE state='succeeded'),2) AS avg_total_ms,
                    round(avg(load_ms) FILTER(WHERE state='succeeded'),2) AS avg_load_ms,
                    count(*) FILTER(WHERE state='succeeded' AND warm=1) AS warm_hits,
                    count(warm) FILTER(WHERE state='succeeded') AS warm_known
                FROM policies p LEFT JOIN tasks t
                    ON t.user=? AND t.kind='infer' AND t.policy=p.policy
                GROUP BY p.pos,p.policy ORDER BY p.pos""", (user,))]

    def interrupt_stale(self):
        """Run once before starting dispatch. Never issue or replay an inference."""
        with self._tx(write=True) as db:
            return db.execute("""UPDATE tasks SET state='interrupted',reason=?
                                 WHERE state IN ('queued','running','cancelling')""",
                              ("上次服务中断，任务未重放。",)).rowcount
