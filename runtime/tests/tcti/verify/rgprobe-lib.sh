# Shared by the rgprobe scripts: corpus and counting helpers. Sourced, not run.
D=/tmp/rgprobe
mkdir -p $D/tree/sub
if [ ! -s $D/corpus.txt ]; then
  i=0
  while [ $i -lt 120 ]; do
    echo "行$i 中文测试 foo bar_baz 数字 $((i*37)) 和 １２３ Ünïcödé ÉCOLE café"
    echo "foo$i food 　全角空格　后面 κόσμος привет мир x$i=3.14 汉字漢字かなカナ 한글"
    echo "plain ascii line $i with foo and FOO, tabs	here"
    i=$((i+1))
  done > $D/corpus.txt
  cp $D/corpus.txt $D/tree/a.txt; cp $D/corpus.txt $D/tree/sub/b.md; head -50 $D/corpus.txt > $D/tree/sub/c.txt
fi
C=$D/corpus.txt
# tally <label> <n> <cmd...>: runs the command n times; prints counts per "rc:md5 of stdout".
tally() {
  label=$1; n=$2; shift 2
  : > $D/tally.tmp
  k=0; t0=$(date +%s.%N)
  while [ $k -lt $n ]; do
    "$@" > $D/out.tmp 2> $D/err.tmp; rc=$?
    echo "$rc:$(md5sum < $D/out.tmp | cut -c1-8):$(head -c 60 $D/err.tmp | tr '\n' ' ')" >> $D/tally.tmp
    k=$((k+1))
  done
  t1=$(date +%s.%N)
  echo "$label | n=$n secs=$(echo "$t1 $t0" | awk '{printf "%.1f", $1-$2}') | $(sort $D/tally.tmp | uniq -c | awk '{$1=$1; printf "%s ; ", $0}')" >> $OUT
}
# The six patterns of the acceptance list, each as: name, then rg arguments.
patterns() {
  rgbin=$1; n=$2; tag=$3; shift 3
  tally "$tag w+"    $n "$@" $rgbin -o '\w+' $C
  tally "$tag d+"    $n "$@" $rgbin -o '\d+' $C
  tally "$tag Han+"  $n "$@" $rgbin -o '\p{Han}+' $C
  tally "$tag bfoob" $n "$@" $rgbin -o '\bfoo\b' $C
  tally "$tag i"     $n "$@" $rgbin -o -i 'école|ünï' $C
  tally "$tag s"     $n "$@" $rgbin -o '格\s后|\s+中' $C
}
