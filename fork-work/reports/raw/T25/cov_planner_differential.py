import subprocess, sys

SQL_ON = """CREATE TABLE msgs(id INTEGER PRIMARY KEY, v TEXT);
INSERT INTO msgs VALUES (1,'a'),(2,'b'),(3,'c');
SELECT cov_reset();
SELECT cov_bind_table('msgs', 0, 1000);
SELECT count(*) FROM msgs;
SELECT cov_mark_absent(0, 1000);
SELECT count(*) FROM msgs;
SELECT sum(id) FROM msgs;
SELECT id FROM msgs ORDER BY id;
"""
SQL_OFF = "SELECT cov_bind_table('msgs', 0, 1000);\nSELECT count(*) FROM msgs;\n"

def run(binary, sql):
    p = subprocess.run([binary, ":memory:"], input=sql, capture_output=True, text=True, timeout=300)
    return p.stdout + p.stderr

on = run("/srv/storage/research/work/simd-conf/tursodb-covplanner-on", SQL_ON)
off = run("/srv/storage/research/work/simd-conf/tursodb-covplanner-off", SQL_OFF)
print("=== ON ===")
print(on)
print("=== OFF (last lines) ===")
print("\n".join(off.splitlines()[-4:]))
checks = [
    ("incomplete before complete", "incomplete coverage" in on),
    ("hole named (0, 1000)", "(0, 1000)" in on),
    ("count exact after absent-fill", "│        3 │" in on),
    ("sum exact 6", "│       6 │" in on),
    ("off: no such function", "cov_bind_table" in off and ("no such function" in off or "not found" in off or "Parse error" in off or "error" in off.lower())),
]
for name, ok in checks:
    print(f"{name}: {'PASS' if ok else 'FAIL'}")
ok = all(v for _, v in checks)
print("COVPLANNERDIFF:", "PASS" if ok else "FAIL")
sys.exit(0 if ok else 1)
