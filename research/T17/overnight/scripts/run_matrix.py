import json, os, resource, subprocess, time
from pathlib import Path
root=Path("/home/arch/turso-nedobot-lab/bench/t17")
bin=str(root/"target/release/t17_distinct")
dbdir=root/"db"; outdir=root/"results"; dbdir.mkdir(exist_ok=True); outdir.mkdir(exist_ok=True)
cases=[(10_000,u) for u in (1,10,1000,10_000)] + [(100_000,u) for u in (1,10,1000,10_000,100_000)] + [(1_000_000,u) for u in (1,10,1000,100_000,1_000_000)] + [(10_000_000,u) for u in (1,1000)]
def run(cmd, path):
    fd=os.open(path,os.O_WRONLY|os.O_CREAT|os.O_TRUNC,0o644)
    pid=os.fork()
    if pid==0:
        os.dup2(fd,1); os.dup2(fd,2); os.close(fd)
        os.execv(cmd[0],cmd)
    os.close(fd)
    _,status,ru=os.wait4(pid,0)
    if status: raise RuntimeError(f"command failed {cmd}: status={status}, log={path}")
    return ru
for n,u in cases:
    db=dbdir/f"t17-n{n}-u{u}.db"; prep=outdir/f"t17-n{n}-u{u}-prepare.log"; query=outdir/f"t17-n{n}-u{u}-query.log"
    t=time.perf_counter(); rp=run([bin,"--mode","prepare","--n",str(n),"--u",str(u),"--db",str(db)],str(prep)); prepare_s=time.perf_counter()-t
    t=time.perf_counter(); rq=run([bin,"--mode","query","--n",str(n),"--u",str(u),"--db",str(db)],str(query)); query_s=time.perf_counter()-t
    line={"n":n,"u":u,"prepare_wall_s":prepare_s,"prepare_peak_rss_kib":rp.ru_maxrss,"query_wall_s":query_s,"query_peak_rss_kib":rq.ru_maxrss,"query_user_s":rq.ru_utime,"query_sys_s":rq.ru_stime,"db_bytes":db.stat().st_size,"query_log":query.name}
    with (outdir/"t17-matrix.jsonl").open("a") as f: f.write(json.dumps(line)+"\n")
    print(json.dumps(line),flush=True)
    db.unlink(missing_ok=True)
    for suffix in ("-wal","-shm"): Path(str(db)+suffix).unlink(missing_ok=True)
