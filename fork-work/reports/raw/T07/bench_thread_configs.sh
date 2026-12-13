#!/bin/bash
E=/home/arch/turso-work/.downstream/cuda-env
LC=/srv/storage/research/llama.cpp
G=/srv/storage/research/work/gguf/embeddinggemma-2-Q4_K_XL.gguf
export TMPDIR=/srv/storage/research/tmp
export LD_LIBRARY_PATH=$E/lib:$LC/build-cuda/bin
W=/srv/storage/research/work

start_cpu() { # port threads log
  setsid nohup $LC/build-cuda/bin/llama-server -m $G --host 127.0.0.1 --port $1 -ngl 0 -t $2 --pooling mean --embedding -c 8192 --parallel 1 -ub 1024 -b 1024 > $3 2>&1 < /dev/null &
  for i in $(seq 1 30); do curl -fsS http://127.0.0.1:$1/health >/dev/null 2>&1 && return 0; sleep 1; done
  echo "START FAIL port $1"; return 1
}
kill_port() { # pid by port match
  for p in $(ps aux | grep -v grep | grep "llama-server" | grep -- "--port $1" | awk '{print $2}'); do kill $p 2>/dev/null; done
  sleep 2
}

cd $W
python3 bench_threads.py tokens
python3 bench_threads.py cuda
nvidia-smi --query-gpu=memory.used,utilization.gpu --format=csv,noheader | sed 's/^/VRAM-after-CUDA-bench: /'

for t in 4 6 8 12; do
  kill_port 18082
  start_cpu 18082 $t logs/cpu-t$t.log || exit 1
  ps aux | grep -v grep | grep -- "--port 18082" | awk -v t=$t '{printf "CPU t%s RSS: %.0f MiB\n", t, $6/1024}'
  python3 bench_threads.py cpu $t
done

# two independent CPU workers, 3 threads each
kill_port 18082; kill_port 18083
start_cpu 18082 3 logs/cpu-w1.log || exit 1
start_cpu 18083 3 logs/cpu-w2.log || exit 1
python3 bench_threads.py twoworker

# CPU+CUDA concurrent, same set
kill_port 18082; kill_port 18083
start_cpu 18082 6 logs/cpu-t6b.log || exit 1
python3 bench_threads.py cpupluscuda
echo BENCH-THREADS-DONE
