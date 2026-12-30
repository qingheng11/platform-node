"""Administrator measurements for the single GPU service.

All queries use submission time. Inference statistics exclude maintenance
tasks. Automatic releases are attributed to the requesting job's policy and
the *released* model. No query selects a prompt, answer or free-text reason.
"""
import csv
from datetime import datetime, timezone
import io
from time import monotonic

if __package__:
    from .store import ACTIVE, FINISHED, SAMPLE_WINDOW_MS, _page, _utc, task_events
    from .web import csv_cell
else:
    from store import ACTIVE, FINISHED, SAMPLE_WINDOW_MS, _page, _utc, task_events
    from web import csv_cell


CSV_LIMIT = 50_000
POINTS = 240
_STATES = {"active": ACTIVE, "finished": FINISHED, "all": ACTIVE + FINISHED}
_STATES.update({s: (s,) for s in ACTIVE + FINISHED})
_FIELDS = ("id", "user", "created_at", "model", "kind", "state", "policy", "warm",
           "wait_ms", "load_ms", "generation_ms", "total_ms", "input_tokens", "output_tokens")
_SELECT = ", ".join("t." + k for k in _FIELDS)


def _since(value):
    if value is None or value == "":
        return None
    if isinstance(value, str) and 16 <= len(value) <= 40 and value[10] == "T":
        try:
            dt = datetime.fromisoformat(value[:-1] + "+00:00" if value.endswith("Z") else value)
            if dt.tzinfo is not None:
                return dt.astimezone(timezone.utc).isoformat(timespec="milliseconds").replace("+00:00", "Z")
        except (ValueError, OverflowError):
            pass
    raise ValueError("请选择有效的实验起始时间，须带时区。")


def tasks(store, actor, engine, limit=20, offset=0, state="all", since=None):
    """One stable page with live times from the dispatcher, never its task text."""
    _page(limit, offset)
    if not isinstance(state, str) or state not in _STATES:
        raise ValueError("无效的任务状态。")
    states = _STATES[state]
    where = "t.created_at>=? AND t.state IN (" + ",".join("?" for _ in states) + ")"
    args = (_since(since) or "", *states)
    # Same lock order as engine.submit. Running first, then oldest waiting.
    with engine.guard, store.admin_read(actor) as db:
        total = db.execute("SELECT count(*) FROM tasks t WHERE " + where, args).fetchone()[0]
        rows = db.execute(f"""SELECT {_SELECT} FROM tasks t WHERE {where}
            ORDER BY CASE WHEN state IN ('running','cancelling') THEN 0
                          WHEN state='queued' THEN 1 ELSE 2 END,
                     CASE WHEN state='queued' THEN seq ELSE -seq END
            LIMIT ? OFFSET ?""", (*args, limit, offset))
        current = {t.job.job_id: t for t in engine.pending}
        if engine.running is not None:
            current[engine.running.job.job_id] = engine.running
        now = monotonic()
        items = []
        for row in rows:
            item = dict(row)
            events = task_events(db, row["id"])
            if events:
                item["events"] = events
            if item["warm"] is not None:
                item["warm"] = bool(item["warm"])
            if item["state"] in ACTIVE and item["id"] in current:
                snapshot = current[item["id"]].view(now)
                if snapshot.get("events"):
                    item["events"] = snapshot["events"]
                for key in ("state", "wait_ms", "total_ms"):
                    item[key] = snapshot[key]
            items.append(item)
        return {"items": items, "total": total}


_AGGREGATE = """
    WITH data AS (
      SELECT model,policy,kind,state,warm,wait_ms,load_ms,generation_ms,total_ms,
             user,input_tokens,output_tokens,
             CAST(strftime('%s',created_at) AS INTEGER)*1000
                 + CAST(substr(created_at,21,3) AS INTEGER) AS start_ms,
             kind='infer' AND state='succeeded' AS ok
      FROM tasks WHERE created_at>=?
    )
    SELECT {dimension}
        count(*) FILTER(WHERE kind='infer') AS submitted,
        count(DISTINCT user) FILTER(WHERE kind='infer') AS users,
        count(*) FILTER(WHERE ok) AS completed,
        count(*) FILTER(WHERE kind='infer' AND state IN ('queued','running','cancelling')) AS active,
        count(*) FILTER(WHERE kind='infer' AND state IN ('failed','expired','unknown','interrupted')) AS failed,
        count(*) FILTER(WHERE kind='infer' AND state='cancelled') AS cancelled,
        round(avg(wait_ms) FILTER(WHERE ok),2) AS avg_wait_ms,
        round(avg(total_ms) FILTER(WHERE ok),2) AS avg_total_ms,
        round(avg(load_ms) FILTER(WHERE ok),2) AS avg_load_ms,
        round(avg(generation_ms) FILTER(WHERE ok),2) AS avg_generation_ms,
        sum(input_tokens) FILTER(WHERE ok) AS input_tokens,
        sum(output_tokens) FILTER(WHERE ok) AS output_tokens,
        count(*) FILTER(WHERE ok AND warm=1) AS warm_hits,
        count(warm) FILTER(WHERE ok) AS warm_known,
        count(*) FILTER(WHERE ok AND warm=0) AS loads,
        count(*) FILTER(WHERE kind='prewarm' AND state='succeeded') AS prewarms,
        count(*) FILTER(WHERE kind='unload' AND state='succeeded') AS unloads,
        CASE WHEN count(*) FILTER(WHERE ok AND total_ms IS NULL)=0
             THEN max(start_ms+total_ms) FILTER(WHERE ok)-min(start_ms) FILTER(WHERE ok)
             END AS elapsed_ms
    FROM data {group}
"""


def _aggregate(db, start, field="", *, blank=False):
    # field is always an internal literal, never an HTTP query parameter.
    query = _AGGREGATE.format(dimension=field + "," if field else "",
                              group="GROUP BY " + field if field else ("WHERE 0" if blank else ""))
    for row in db.execute(query, (start,)):
        span = row["elapsed_ms"]
        rate = round(1000 * row["completed"] / span, 6) if span and span > 0 else None
        yield dict(row, evictions=0, throughput_rps=rate)


def _samples(db, start, end):
    def ms(stamp):
        return round(datetime.fromisoformat(stamp.replace("Z", "+00:00")).timestamp() * 1000)

    newest = ms(end)
    earliest = newest - SAMPLE_WINDOW_MS
    if start:
        earliest = max(earliest, ms(start))
    low, high = db.execute("SELECT min(at_ms),max(at_ms) FROM gpu_samples WHERE at_ms BETWEEN ? AND ?",
                           (earliest, newest)).fetchone()
    if low is None:
        return []
    step = (high - low) // POINTS + 1
    # Keep the highest sample in each interval. Choose its earliest timestamp
    # for equal maxima so that brief memory pressure remains visible.
    rows = db.execute("""SELECT at_ms,used_mib,total_mib FROM (
               SELECT at_ms,used_mib,total_mib,
                      row_number() OVER (PARTITION BY (at_ms-?)/? ORDER BY used_mib DESC, at_ms) AS pos
               FROM gpu_samples WHERE at_ms BETWEEN ? AND ?
           ) WHERE pos=1 ORDER BY at_ms""", (low, step, low, high))
    return [dict(at=datetime.fromtimestamp(r[0]/1000, timezone.utc).isoformat(
        timespec="milliseconds").replace("+00:00", "Z"), used_mib=r[1], total_mib=r[2]) for r in rows]


def summary(store, actor, since=None):
    since = _since(since)
    start = since or ""
    with store.admin_read(actor) as db:
        end = _utc()
        totals = next(_aggregate(db, start))
        empty = next(_aggregate(db, start, blank=True))
        policies = {p: dict(empty, policy=p) for p in ("fifo", "warm", "cost")}
        policies.update((r["policy"], r) for r in _aggregate(db, start, "policy"))
        models = {r["model"]: r for r in _aggregate(db, start, "model")}
        for model, policy, count in db.execute("""
            SELECT e.model,e.policy,count(*) FROM model_evictions e
            JOIN tasks t ON e.task_id=t.id WHERE t.created_at>=?
            GROUP BY e.model,e.policy""", (start,)):
            totals["evictions"] += count
            policies[policy]["evictions"] += count
            models.setdefault(model, dict(empty, model=model))["evictions"] += count
        samples = _samples(db, since, end)
    return dict(since=since, as_of=end, summary=totals, policies=list(policies.values()),
                models=sorted(models.values(), key=lambda r: (-r["submitted"], r["model"])),
                samples=samples, peak_mib=max((r["used_mib"] for r in samples), default=None))


def export(store, actor, since=None):
    """CSV with final measurements. In-flight timers can still change."""
    start = _since(since) or ""
    output = io.StringIO(newline="")
    writer = csv.writer(output, quoting=csv.QUOTE_ALL)
    writer.writerow((*_FIELDS, "evicted_models"))
    with store.admin_read(actor) as db:
        rows = db.execute(f"""SELECT {_SELECT},
                    (SELECT group_concat(model,'|') FROM model_evictions WHERE task_id=t.id)
                    AS evicted_models
                FROM tasks t WHERE t.created_at>=? ORDER BY t.seq LIMIT ?""",
                          (start, CSV_LIMIT + 1))
        for index, row in enumerate(rows):
            if index >= CSV_LIMIT:
                raise ValueError("导出超过 50,000 条，请缩短实验时间范围。")
            writer.writerow(csv_cell(value) for value in row)
    return output.getvalue().encode("utf-8-sig")
