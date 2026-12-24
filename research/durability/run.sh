set -eu
mkdir -p durability
python3 -B binance-usdc-mm/verification/durability.py core14/header seven second native core3 core5 core6 core7 core8 core9 core10 core11 core12 core13 core14 >durability/log
python3 -B durability/report.py
(cd binance-usdc-mm && python3 -B -m unittest discover -s verification)
python3 -B binance-usdc-mm/verification/terminal_depth.py >durability/depth.log
python3 -B durability/exit_report.py
