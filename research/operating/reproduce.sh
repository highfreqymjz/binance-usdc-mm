set -eu
V=binance-usdc-mm/verification
python3 -B "$V/operating.py" core14/header core14 core13 core12 seven second native core3 core5 core6 core7 core8 core9 core10 core11
for d in core13 core14; do
    python3 -B "$V/conditional_score.py" "$d" > "operating/$d-delay.json"
done
python3 -B operating/report.py > operating/results
python3 -B operating/summary.py
python3 -B -m unittest discover -s "$V"
