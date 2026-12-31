#!/bin/bash
# The workspace (9p) part of guest-bench.sh, with start and end times:  bash gb9p.sh [REPS] [LABEL]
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
echo "$label start $(date +%T.%N | cut -c1-12) $(grep -o 'cache=[^,]*' /proc/mounts | head -1)" >> "$out"
measure 'stat 100 ws' 'NO_OFFLOAD=1 find gb-tree -type f | xargs stat -c %s'
measure 'cat 100 ws' 'cat gb-tree/*/*'
measure 'write 30 ws' 'for i in $(seq 30); do echo $i > gb-tree/w$i; done; rm gb-tree/w*'
measure 'git status ws' 'cd gb-tree && git init -q && git -c safe.directory="*" add -A && git -c safe.directory="*" status --porcelain | wc -l; rm -rf .git'
echo "$label done $(date +%T.%N | cut -c1-12)" >> "$out"
