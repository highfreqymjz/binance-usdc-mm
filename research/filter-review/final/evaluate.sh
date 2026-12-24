set -euo pipefail
here="$(cd "$(dirname "$0")" && pwd)"
cd "$here"
shasum -a 256 -c protocol.sha256
python3 -B verification/stopped_book.py new test.csv >test.json
python3 -B verification/stopped_value.py train.csv test.csv new forecast.csv >scores.json
python3 -B verification/stopped_attribution.py forecast.csv >attribution.json
python3 -B - <<'PY'
from pathlib import Path
import json
reports=[json.loads(line) for line in Path('new/report10').open()]
end=reports[-1]
p=end['pipeline']
startup=next(r for r in reports if r.get('installed'))
result=dict(first_s=(startup['as_of_ns']-reports[0]['as_of_ns'])/1e9,
            levels=max((r.get('ladder_levels') or 0) for r in reports),
            fault_records=sum(bool(r.get('fault')) for r in reports),
            max_backlog_ms=p['cost']['backlog_maximum_lag_ns']/1e6,
            fit=end['math_cost']['fit'],**{k:p.get(k) for k in
            ('resynchronizations','model_installs','parameter_installs','control_installs','last_error')})
Path('pipeline.json').write_text(json.dumps(result,indent=2))
print(result)
PY
python3 -B verification/stage_audit.py new >stage.json
python3 -B verification/latent_study.py prior training new train.csv test.csv >latent.json
