# After the QEMU fix: every line of the result must read as stated in ripgrep-notes.md.
cd /root/workspace
. ./rgprobe-lib.sh
OUT=/root/workspace/rgprobe-out-verify.txt; : > $OUT
for t in t1 t3 t4; do cp rgprobe-$t $D/$t && chmod +x $D/$t; done
echo "start $(date)" >> $OUT
$D/t3 >> $OUT 2>&1
for t in hm_grow hm_reserved hm_u64; do $D/t1 $t > $D/t.out 2>&1; echo "t1 rc=$? $(grep -v T1-DONE $D/t.out | head -c 400)" >> $OUT; done
$D/t4 > $D/t4.out 2>&1; echo "t4 lines differing from the Mac reference: $(diff rgprobe-t4-mac.txt $D/t4.out | grep -c '^>')" >> $OUT
diff rgprobe-t4-mac.txt $D/t4.out | grep '^>' | head -20 >> $OUT
patterns /opt/dsh-tools/bin/rg 20 rg
tally "rg tree" 10 /opt/dsh-tools/bin/rg -c '\w+' $D/tree
tally "rg -j flag" 20 /opt/dsh-tools/bin/rg -j1 --no-config -o 'foo' $C
echo "end $(date)" >> $OUT
echo PROBE-FINISHED
