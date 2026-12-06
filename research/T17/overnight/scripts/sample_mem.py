import os,subprocess,time,json
from pathlib import Path
root=Path("/home/arch/turso-nedobot-lab/bench/t17"); b=str(root/"target/release/t17_distinct"); dbdir=root/"db"; outdir=root/"results"
cases=[(1_000_000,1_000),(1_000_000,1_000_000),(10_000_000,1_000)]
def status(pid):
 d={}
 try:
  for line in Path(f"/proc/{pid}/status").read_text().splitlines():
   if line.startswith(("VmRSS:","VmHWM:","RssAnon:","RssFile:","VmSwap:")):
    k,v,*_=line.replace(":"," ").split(); d[k]=int(v)
 except (FileNotFoundError,ProcessLookupError): pass
 return d
for n,u in cases:
 db=dbdir/f"sample-n{n}-u{u}.db"; prep=outdir/f"sample-n{n}-u{u}-prepare.log"
 subprocess.run([b,"--mode","prepare","--n",str(n),"--u",str(u),"--db",str(db)],stdout=prep.open("w"),stderr=subprocess.STDOUT,check=True)
 out=(outdir/f"sample-n{n}-u{u}-query.log").open("w")
 p=subprocess.Popen([b,"--mode","query","--db",str(db)],stdout=out,stderr=subprocess.STDOUT)
 peaks={}; samples=0
 while p.poll() is None:
  s=status(p.pid); samples+=1
  for k,v in s.items(): peaks[k]=max(peaks.get(k,0),v)
  time.sleep(.001)
 p.wait(); out.close()
 result={"n":n,"u":u,"sample_count":samples,"sampled_highwater_kib":peaks.get("VmHWM"),"sampled_max_rss_anon_kib":peaks.get("RssAnon"),"sampled_max_rss_file_kib":peaks.get("RssFile"),"log":f"sample-n{n}-u{u}-query.log"}
 with (outdir/"t17-memory-samples.jsonl").open("a") as f:f.write(json.dumps(result)+"\n")
 print(json.dumps(result),flush=True)
 db.unlink(missing_ok=True)
 for suffix in ("-wal","-shm"):Path(str(db)+suffix).unlink(missing_ok=True)
