"""From core14 with PYTHONPATH=../binance-usdc-mm/verification. Redirect stdout to sensitivity."""
from pathlib import Path
import json
from book_filter import frontier_control, audit
f=frontier_control(Path('../core13'))
Path('cohort.json').write_text(json.dumps(f))
print(json.dumps(audit(f,Path('.')),allow_nan=False,indent=2))
