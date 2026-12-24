set -eu
V=../binance-usdc-mm/verification
ln -sf report report10
python3 -B "$V/native_capture.py" . >chain.json
python3 -B diagnostics.py >summary
python3 -B burst.py >burst
python3 -B compare.py >comparison
python3 -B visible.py >visible
python3 -B "$V/priority_value.py" . >priority.json
python3 -B "$V/priority_value.py" ../core9 >previous-priority.json
python3 -B "$V/study_comparison.py" . >selected.json
python3 -B "$V/stopped_book.py" . events.csv >stopped.json
python3 -B "$V/stopped_value.py" train.csv events.csv . forecast.csv >value.json
python3 -B metrics.py >results
python3 -B "$V/stopped_attribution.py" forecast.csv >attribution.json
python3 -B "$V/receipt_order.py" ../core9 . >order
python3 -B blocks.py >blocks
python3 -B cpu.py >cpu-summary
python3 -B levels.py >levels
python3 -B latency.py >latency
python3 -B queue.py >queue
python3 -B common.py >common
python3 -B increment.py >increment
