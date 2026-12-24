set -eu
V=../binance-usdc-mm/verification
ln -sf report report10
python3 -B "$V/native_capture.py" . >chain.json
python3 -B diagnostics.py >summary
python3 -B burst.py >burst
python3 -B compare.py >comparison
python3 -B visible.py >visible
python3 -B "$V/priority_value.py" . >priority.json
python3 -B "$V/priority_value.py" ../native >previous-priority.json
python3 -B "$V/study_comparison.py" . >selected.json
python3 -B "$V/stopped_book.py" . events.csv >stopped.json
python3 -B "$V/stopped_value.py" ../native/events.csv events.csv . forecast.csv >value.json
python3 -B metrics.py >results
