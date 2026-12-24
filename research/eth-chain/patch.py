from pathlib import Path
from difflib import unified_diff
d=Path('../eth-chain')
files=[Path('crates/mm-core/src')/n for n in ['control/execution.rs','engine.rs','engine/account.rs','engine/initialization.rs','engine/event_commit.rs','engine/event_reducer.rs','engine/market_evidence.rs','facts.rs','facts/depth.rs']]
files.extend([Path('crates/exchange-connectors/src')/n for n in ['market.rs','stream.rs']])
files.append(Path('docs/FINAL_SYSTEM_DESIGN.md'))
with (d/'ETHUSDC.patch').open('w') as out:
 for p in files:
  out.writelines(unified_diff((d/p.name).read_text().splitlines(True),p.read_text().splitlines(True),'a/'+str(p),'b/'+str(p)))
