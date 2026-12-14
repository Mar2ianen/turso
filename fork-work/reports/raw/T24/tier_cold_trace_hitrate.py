"""Cold-cache Anatase equal-RAM trace (tier on/off, 512 KiB).

No passwordless sudo for drop_caches, so OS cache eviction
is forced by streaming-reading >=24 GB of unrelated files
(/nix/store on NVMe) until the 368 MB DB copy is evicted
(verified by a sequential-read probe: cold ~seconds at HDD
speed vs instant when cached). Per-mode fresh copy of the
Anatase DB, eviction after copy, then measured phase in one
CLI process with per-line .timer totals; physical read_bytes
polled from /proc/<pid>/io.
"""
import subprocess, os, shutil, sys, re, time, threading, statistics

BIN = "/srv/storage/research/work/simd-conf/tursodb-tier-hitrate"
SRC = "/srv/storage/research/work/anatase-copy/messages.db"
WORK = os.environ.get("TIER_COLD_WORK", "/srv/storage/research/work/tier-cold")
TOTAL = 2097152
ID_LO, ID_HI = 1002690, 3342815

def evict_os_cache(path):
    """Evict one file's pages from the OS cache directly via
    posix_fadvise(DONTNEED) after fdatasync (no sudo needed;
    drop_caches is unavailable passwordless)."""
    fd = os.open(path, os.O_RDWR)
    try:
        os.fdatasync(fd)
        if hasattr(os, "posix_fadvise"):
            os.posix_fadvise(fd, 0, 0, os.POSIX_FADV_DONTNEED)
    finally:
        os.close(fd)
    return os.path.getsize(path)

def probe_read_seconds(path):
    t0 = time.time()
    with open(path, "rb") as f:
        while f.read(4 << 20):
            pass
    return time.time() - t0

def measured_lines(on):
    # Equal 2 MiB soft total. Hot capacity has a 200-page
    # floor (MINIMUM_PAGE_CACHE_SIZE_IN_PAGES), so off =
    # cache_size=-2048 (512 plain pages); on = cache_size=200
    # (200 hot pages = 800 KiB reserve) + ~1.28 MiB tier
    # allowance (TOTAL - hot_capacity*page_size), recomputed
    # at each retain. (Earlier 512 KiB traces silently had
    # allowance 0 in "on" mode — found via the new counters.)
    lines = [".timer on", "PRAGMA cache_size=200;" if on else "PRAGMA cache_size=-2048;"]
    state = 777
    def rnd(n):
        nonlocal state
        state = (state * 6364136223846793005 + 1442695040888963407) % (1 << 64)
        return (state >> 33) % n
    for k in range(1200):
        i = ID_LO + rnd(ID_HI - ID_LO)
        lines.append(f"SELECT substr(text,1,60) FROM messages WHERE id={i};")
        if k % 30 == 29:
            a = ID_LO + rnd(ID_HI - ID_LO - 1000)
            lines.append(f"SELECT count(*) FROM messages WHERE id BETWEEN {a} AND {a+999};")
    lines.append("PRAGMA compressed_tier_stats;")
    return lines

def poll_read_bytes(pid, stop, out):
    peak = 0
    while not stop.is_set():
        try:
            with open(f"/proc/{pid}/io") as f:
                for ln in f:
                    if ln.startswith("read_bytes:"):
                        peak = int(ln.split()[1])
        except FileNotFoundError:
            break
        time.sleep(0.02)
    out.append(peak)

def parse_totals(text):
    vals = []
    for m in re.finditer(r"total: ([\d.]+) (us|ms|s)\b", text):
        v, unit = float(m.group(1)), m.group(2)
        vals.append(v * (1e-3 if unit == "us" else 1.0 if unit == "ms" else 1000.0))
    return vals

def strip_stats(text):
    # Also drop the final compressed_tier_stats table (values
    # legitimately differ between modes; parsed separately).
    idx = text.rfind("hits │ misses")
    if idx >= 0:
        # cut from the table's top border line before the header
        start = text.rfind("\n", 0, text.rfind("┌", 0, idx))
        text = text[:start]
    return "\n".join(ln for ln in text.splitlines()
                     if not ln.startswith(("Command stats:", "query execution stats:",
                                            "total:", "Execution:", "I/O:", "---")))

def parse_tier_stats(text):
    lines = text.splitlines()
    for i, ln in enumerate(lines):
        if "hits" in ln and "misses" in ln and "│" in ln:
            for j in range(i + 1, min(i + 5, len(lines))):
                cells = [c.strip() for c in lines[j].split("│") if c.strip()]
                if len(cells) == 4 and all(c.lstrip("-").isdigit() for c in cells):
                    return tuple(int(c) for c in cells)
    return None

def pct(vals, q):
    s = sorted(vals)
    return s[min(len(s) - 1, int(q * len(s)))]

def run_mode(tag, on, lines):
    d = os.path.join(WORK, tag)
    os.makedirs(d, exist_ok=True)
    db = os.path.join(d, "messages.db")
    shutil.copyfile(SRC, db)
    print(f"[{tag}] evicting DB copy from OS cache (fadvise)...", flush=True)
    n = evict_os_cache(db)
    probe = probe_read_seconds(db)
    print(f"[{tag}] fadvise-dropped {n/1e6:.0f} MB copy; probe sequential read: {probe:.2f}s", flush=True)
    assert probe > 2.0, f"eviction ineffective (probe {probe:.2f}s)"
    # The probe re-warmed the whole file; evict again so the
    # measured phase starts cold.
    evict_os_cache(db)
    env = dict(os.environ)
    env.pop("TURSO_COMPRESSED_CACHE_TOTAL", None)
    if on:
        env["TURSO_COMPRESSED_CACHE_TOTAL"] = str(TOTAL)
    stop = threading.Event(); reads = []
    proc = subprocess.Popen([BIN, db], stdin=subprocess.PIPE, stdout=subprocess.PIPE,
                            stderr=subprocess.STDOUT, text=True, env=env)
    t = threading.Thread(target=poll_read_bytes, args=(proc.pid, stop, reads), daemon=True)
    t.start()
    t0 = time.time()
    out, _ = proc.communicate("\n".join(lines) + "\n", timeout=1800)
    wall = time.time() - t0
    stop.set(); t.join(timeout=2)
    vals = parse_totals(out)[2:-1]  # drop pragma line total
    stats = parse_tier_stats(out)
    res = {
        "n": len(vals), "p50": pct(vals, .5), "p95": pct(vals, .95), "p99": pct(vals, .99),
        "mean": statistics.mean(vals), "max": max(vals),
        "read_bytes": reads[0] if reads else -1,
        "wall": wall, "probe_s": probe, "clean": strip_stats(out),
        "db_bytes": os.path.getsize(db),
        "tier_stats": stats,
    }
    ts = res["tier_stats"]
    hitrate = (ts[0] / (ts[0] + ts[1]) * 100.0) if ts and (ts[0] + ts[1]) > 0 else float("nan")
    print(f"{tag}: n={res['n']} wall={wall:.1f}s p50={res['p50']:.2f}ms p95={res['p95']:.2f}ms "
          f"p99={res['p99']:.2f}ms mean={res['mean']:.2f}ms max={res['max']:.2f}ms "
          f"read_bytes={res['read_bytes']} probe={probe:.2f}s tier_stats(hits,misses,entries,bytes)={ts} hit_rate={hitrate:.2f}%", flush=True)
    return res

shutil.rmtree(WORK, ignore_errors=True)
os.makedirs(WORK)
lines_by_mode = {True: measured_lines(True), False: measured_lines(False)}
order = sys.argv[1] if len(sys.argv) > 1 else "off,on"
results = {}
for tag in order.split(","):
    results[tag] = run_mode(tag, tag == "on", lines_by_mode[tag == "on"])
off, on = results["off"], results["on"]
same = off["clean"] == on["clean"]
print("outputs identical:", same)
print(f"cold p50 on/off: {on['p50']:.2f}/{off['p50']:.2f} ms; mean on/off: {on['mean']:.2f}/{off['mean']:.2f} ms")
print(f"physical read_bytes on/off: {on['read_bytes']}/{off['read_bytes']}")
print(f"tier stats on={on['tier_stats']} off={off['tier_stats']}")
ok = same and on["n"] == off["n"] and off["n"] > 1000
print("COLDEQUALRAM:", "PASS" if ok else "FAIL")
sys.exit(0 if ok else 1)
