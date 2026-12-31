#!/bin/bash
# Run in the guest's bash from the workspace:  bash guest-bench.sh [REPS] [LABEL]
# Appends "label<TAB>name<TAB>median ms<TAB>all runs" lines to guest-bench.txt.
reps=${1:-3}
label=${2:-run}
out=guest-bench.txt
now() { date +%s%N; }
if [ ! -d gb-tree/d9 ]; then
    for d in 0 1 2 3 4 5 6 7 8 9; do
        mkdir -p gb-tree/d$d
        for f in $(seq 0 9); do printf '%0200d' "$f" > gb-tree/d$d/f$f.txt; done
    done
fi
measure() { # name command
    local name=$1 cmd=$2 times=()
    for ((i = 0; i < reps; i++)); do
        local s=$(now)
        bash -c "$cmd" >/dev/null 2>&1
        times+=($(( ($(now) - s) / 1000000 )))
    done
    local med=$(printf '%s\n' "${times[@]}" | sort -n | sed -n "$(( (reps + 1) / 2 ))p")
    printf '%s\t%s\t%s\t%s\n' "$label" "$name" "$med" "${times[*]}" >> "$out"
}
echo "$label cpu=$(grep -m1 -o 'CPU part.*' /proc/cpuinfo | head -1) nproc=$(nproc) cmdline=$(cat /proc/cmdline) $(grep -o 'Spectre[^ ]*' /sys/devices/system/cpu/vulnerabilities/spectre_v2 2>/dev/null; cat /sys/devices/system/cpu/vulnerabilities/spectre_v2 2>/dev/null)" >> "$out"
measure 'true x20' 'for i in $(seq 20); do /bin/true; done'
measure 'bash -c : x10' 'for i in $(seq 10); do bash -c :; done'
measure 'bwrap true x5' 'for i in 1 2 3 4 5; do bwrap --ro-bind / / --dev /dev --unshare-pid --proc /proc --die-with-parent -- /bin/true; done'
measure 'syscalls 20k' 'python3 -c "
import os
for i in range(20000): os.stat(\"/\")"'
measure 'python3 import json' 'python3 -c "import json"'
measure 'node -e 0' 'node -e 0'
measure 'python3 loop 1e6' 'python3 -c "
s=0
for i in range(1000000): s+=i"'
measure 'stat 100 ws' 'NO_OFFLOAD=1 find gb-tree -type f | xargs stat -c %s'
measure 'cat 100 ws' 'cat gb-tree/*/*'
measure 'write 30 ws' 'for i in $(seq 30); do echo $i > gb-tree/w$i; done; rm gb-tree/w*'
measure 'git status ws' 'cd gb-tree && git init -q && git -c safe.directory="*" add -A && git -c safe.directory="*" status --porcelain | wc -l; rm -rf .git'
echo "$label done" >> "$out"
tail -n 13 "$out"
