set -eu
V=../binance-usdc-mm/verification
python3 -B "$V/conditional_score.py" . >conditional
python3 -B "$V/book_filter.py" filter.json . >filtered
python3 -B "$V/pending_service.py" ../core13 . >pending
python3 -B "$V/continuous_cash.py" . >cash
python3 -B "$V/packet_support.py" . new-marks >marks
