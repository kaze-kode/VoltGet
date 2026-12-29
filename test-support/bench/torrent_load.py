# SPDX-License-Identifier: AGPL-3.0-only
"""Torrent resource numbers (S8): the Core with 0, 1, 10 and 50 torrents, sampled from outside.

    python torrent_load.py --seeder <qa_seed_many.exe> --load <voltget-torrent-load.exe> --work <folder>
                           [--counts 0,1,10,50] [--cap-per-torrent 102400] [--out <folder>]

One seeder process serves the largest count of torrents on loopback (its own process, so its memory is not
counted). For each count a fresh `voltget-torrent-load` (the release-built Core, no test features) is started
with its own state; at each `MARK` it holds still and this driver samples the process three times (private
bytes, working set, threads, handles) and reads its CPU time at the start and end of the window.
Run it under BENCH.LOCK (CPU numbers); results go to --out as JSON lines and a Markdown table.
"""
import argparse
import json
import os
import shutil
import statistics
import subprocess
import sys
import threading
import time

PS = ("$p = Get-Process -Id {pid} -ErrorAction Stop; "
      "[pscustomobject]@{{private=$p.PrivateMemorySize64; ws=$p.WorkingSet64; threads=$p.Threads.Count; "
      "handles=$p.HandleCount; cpu=$p.TotalProcessorTime.TotalSeconds}} | ConvertTo-Json -Compress")


def sample(pid):
    r = subprocess.run(["powershell", "-NoProfile", "-Command", PS.format(pid=pid)], capture_output=True, text=True)
    return json.loads(r.stdout) if r.returncode == 0 and r.stdout.strip() else None


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("--seeder", required=True)
    ap.add_argument("--load", required=True)
    ap.add_argument("--work", required=True)
    ap.add_argument("--counts", default="0,1,10,50")
    # Per torrent, so every count is still transferring through the 20 s window (4 MiB at 100 KiB/s: 40 s).
    ap.add_argument("--cap-per-torrent", type=int, default=100 * 1024)
    ap.add_argument("--out", required=True)
    a = ap.parse_args()
    counts = [int(c) for c in a.counts.split(",")]
    os.makedirs(a.out, exist_ok=True)
    seed_dir = os.path.join(a.work, "seed")
    shutil.rmtree(a.work, ignore_errors=True)
    os.makedirs(seed_dir)

    seeder = subprocess.Popen([a.seeder, seed_dir, str(max(counts))], stdin=subprocess.PIPE, stdout=subprocess.PIPE, text=True)
    line = seeder.stdout.readline().split()
    if len(line) != 3 or line[0] != "SEEDING":
        sys.exit("seeder: %r" % line)
    peer = line[1]
    print("seeder at", peer, "with", line[2], "torrents", flush=True)
    cores = os.cpu_count() or 1
    rows = []
    jl = open(os.path.join(a.out, "torrent-load.jsonl"), "w", encoding="utf-8")
    try:
        for n in counts:
            work = os.path.join(a.work, "run-%d" % n)
            proc = subprocess.Popen([a.load, work, peer, os.path.join(seed_dir, "torrents"), str(n), str(max(1, n) * a.cap_per_torrent)],
                                    stdout=subprocess.PIPE, stderr=subprocess.STDOUT, text=True)
            rec = {"count": n, "cap_bps": max(1, n) * a.cap_per_torrent, "windows": {}}
            pid = None
            win = None
            for raw in proc.stdout:
                parts = raw.split()
                if not parts:
                    continue
                key = parts[0]
                if key == "PID":
                    pid = int(parts[1])
                elif key in ("CORE_READY", "ENGINE_READY"):
                    rec[key.lower() + "_ms"] = int(parts[1])
                elif key == "COMPLETE":
                    rec["complete_s"] = float(parts[1])
                elif key == "MARK":
                    label = parts[1]
                    start = sample(pid)
                    t0 = time.monotonic()
                    snaps = []
                    done = threading.Event()

                    def poll(pid=pid, snaps=snaps, done=done):
                        for delay in (2, 5, 5):
                            if done.wait(delay):
                                return
                            s = sample(pid)
                            if s:
                                snaps.append(s)
                    th = threading.Thread(target=poll)
                    th.start()
                    win = (label, start, t0, snaps, done, th)
                elif key == "END" and win:
                    label, start, t0, snaps, done, th = win
                    end = sample(pid)
                    wall = time.monotonic() - t0
                    done.set()
                    th.join()
                    med = lambda k: statistics.median(s[k] for s in snaps) if snaps else None
                    rec["windows"][label] = {
                        "private_mb": round(med("private") / 2**20, 1) if snaps else None,
                        "working_set_mb": round(med("ws") / 2**20, 1) if snaps else None,
                        "threads": med("threads"),
                        "handles": med("handles"),
                        "cpu_core_pct": round(100 * (end["cpu"] - start["cpu"]) / wall, 2) if start and end else None,
                        "cpu_machine_pct": round(100 * (end["cpu"] - start["cpu"]) / wall / cores, 3) if start and end else None,
                        "samples": len(snaps),
                    }
                    win = None
                elif key in ("DONE",):
                    pass
                else:
                    print("load:", raw.rstrip(), flush=True)
            proc.wait()
            rec["exit"] = proc.returncode
            print(json.dumps(rec), flush=True)
            jl.write(json.dumps(rec) + "\n")
            jl.flush()
            rows.append(rec)
    finally:
        seeder.stdin.close()
        try:
            seeder.wait(30)
        except subprocess.TimeoutExpired:
            seeder.kill()
        jl.close()

    md = ["| torrents | window | private MB | working set MB | threads | handles | CPU % of one core | timings |",
          "|---|---|---|---|---|---|---|---|"]
    for r in rows:
        timing = "core %s ms" % r.get("core_ready_ms")
        if "engine_ready_ms" in r:
            timing += "; engine %s ms; all complete %s s after the cap was lifted" % (r["engine_ready_ms"], r.get("complete_s"))
        for label, w in r["windows"].items():
            md.append("| %d | %s | %s | %s | %s | %s | %s | %s |" % (r["count"], label, w["private_mb"], w["working_set_mb"], w["threads"],
                                                                 w["handles"], w["cpu_core_pct"], timing))
            timing = ""
        if r.get("exit"):
            md.append("| %d | exit %s | | | | | | |" % (r["count"], r["exit"]))
    open(os.path.join(a.out, "torrent-load.md"), "w", encoding="utf-8").write("\n".join(md) + "\n")
    print("\n".join(md))
    sys.exit(1 if any(r.get("exit") for r in rows) else 0)


if __name__ == "__main__":
    main()
