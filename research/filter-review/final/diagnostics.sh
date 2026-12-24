set -euo pipefail
cd "$(dirname "$0")"
python3 -B audit_online.py >online.json
python3 -B verification/event_condition.py prior new test.csv >conditioned.json
python3 -B verification/event_condition.py training new test.csv >conditioned_train.json
rustc -O dedup.rs
python3 -B dedup.py <new/stream.jsonl | ./dedup | awk '{a+=$2;b+=$3}END{print NR,a,b}' >dedup.txt
