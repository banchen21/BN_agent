"""解析 atrace 文本输出，统计各切片耗时（用于定位 UI 线程卡顿）。"""
import collections
import sys

PIPE = chr(124)
MARK = "tracing_mark_write: "

path = sys.argv[1] if len(sys.argv) > 1 else "/tmp/tr.txt"
lines = open(path, encoding="utf-8", errors="replace").read().splitlines()

stack = collections.defaultdict(list)
durs = collections.defaultdict(list)

for ln in lines:
    if MARK not in ln:
        continue
    pre, payload = ln.split(MARK, 1)
    if payload[:2] not in ("B" + PIPE, "E" + PIPE):
        continue
    parts = payload.split(PIPE, 2)
    if len(parts) < 2:
        continue
    try:
        ts = float(pre.strip().split()[-1].rstrip(":"))
    except ValueError:
        continue
    try:
        pid = int(pre.split("(")[1].split(")")[0].strip())
        tid = int(pre.strip().split("(")[0].strip().split("-")[-1])
    except Exception:
        continue
    key = (pid, tid)
    if payload[0] == "B":
        stack[key].append((parts[2], ts))
    elif stack[key]:
        name, t0 = stack[key].pop()
        durs[key + (name,)].append((ts - t0) * 1000)

if not durs:
    print("no slices parsed")
    sys.exit(1)

app_pid = int(sys.argv[2]) if len(sys.argv) > 2 else max(
    {p for (p, t, n) in durs},
    key=lambda p: sum(len(v) for (pp, tt, n2), v in durs.items() if pp == p),
)
print("pid:", app_pid)

rows = sorted(
    [
        (max(v), n, t, len(v), sorted(v)[len(v) // 2])
        for (p, t, n), v in durs.items()
        if p == app_pid and max(v) >= 6
    ],
    reverse=True,
)
for mx, n, t, c, p50 in rows[:30]:
    print("%-46s tid=%6d n=%4d max=%7.1fms p50=%6.1f" % (n[:46], t, c, mx, p50))
