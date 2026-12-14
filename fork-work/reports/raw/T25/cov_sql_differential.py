import subprocess, sys

SQL = """SELECT cov_reset();
SELECT cov_declare_range(0, 1000, 1);
SELECT cov_put(5, X'01', 1, 1, 0, 1);
SELECT cov_count(0, 1000, 1);
"""

def run(binary):
    p = subprocess.run([binary, ":memory:"], input=SQL, capture_output=True, text=True, timeout=300)
    return (p.stdout + p.stderr).strip()

on = run("/srv/storage/research/work/simd-conf/tursodb-cov-on")
off = run("/srv/storage/research/work/simd-conf/tursodb-cov-off")
print("=== feature ON (last lines) ===")
print("\n".join(on.splitlines()[-6:]))
print("=== feature OFF (last lines) ===")
print("\n".join(off.splitlines()[-6:]))
ok = ("incomplete coverage" in on) and ("cov_count" in off and ("no such function" in off or "not found" in off or "no such" in off))
print("COVDIFF:", "PASS" if ok else "CHECK ABOVE")
sys.exit(0 if ok else 1)
