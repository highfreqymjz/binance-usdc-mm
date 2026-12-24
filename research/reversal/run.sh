set -eu
mkdir -p reversal passive impact
for mode in touch passive impact; do
 python3 -B binance-usdc-mm/verification/reversal.py core14/header seven second native core3 core5 core6 core7 core8 core9 core10 core11 core12 core13 core14 --mode "$mode"
done
python3 -B reversal/report.py
python3 -B -m unittest discover -s binance-usdc-mm/verification
