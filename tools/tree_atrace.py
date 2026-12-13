"""打印某进程最长一帧内的切片树（按耗时排序），用于定位重组/布局/绘制开销。"""
import collections
import sys

PIPE = chr(124)
MARK = "tracing_mark_write: "

path = sys.argv[1]
app_pid = int(sys.argv[2])
lines = open(path, encoding="utf-8", errors="replace").read().splitlines()

stack = collections.defaultdict(list)
slices = []  # (start, dur, depth, name, tid)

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
    if pid != app_pid:
        continue
    key = (pid, tid)
    if payload[0] == "B":
        stack[key].append((parts[2], ts))
    elif stack[key]:
        name, t0 = stack[key].pop()
        slices.append((t0, (ts - t0) * 1000, len(stack[key]), name, tid))

frames = [s for s in slices if s[3].startswith("Choreographer#doFrame")]
frames.sort(key=lambda s: -s[1])
f = frames[0]
print("frame start %.3f dur %.1fms tid=%d" % (f[0], f[1], f[4]))
children = [
    s for s in slices
    if s[0] >= f[0] and s[0] <= f[0] + f[1] / 1000.0 and s[4] == f[4]
]
for start, dur, depth, name, tid in sorted(children, key=lambda s: (s[0], -s[1])):
    if dur < 0.6:
        continue
    print("%s%-58s %8.2fms" % ("  " * max(0, depth - f[2]), name[:58], dur))
