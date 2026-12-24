set -eu
i=0
for p in "$HOME/Desktop/high freq/SOLUSDC-audit15" "$HOME/Desktop/high freq/SOLUSDC-audit16" ../tokyo-public ../pressure/new ../queue/new; do
 i=$((i+1))
 python3 -B verification/study_tail.py --extract "$p" ../tail/p$i
done
set -- ../tail/p1
for i in 2 3 4 5; do
 set -- "$@" "../tail/p$i"
 python3 -B verification/study_tail.py "$@"
done
python3 -B ../tail/analyze.py p2 p3 p4 p5
