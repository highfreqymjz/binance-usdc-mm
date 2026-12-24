from pathlib import Path
import time,json
root=Path.cwd()
pids=[]
for p in Path('/proc').glob('[0-9]*'):
 try:
  if (p/'exe').resolve()==root/'study' and (p/'cwd').resolve()==root:pids.append(p)
 except OSError:pass
assert len(pids)==1
p=pids[0]
with open('cpu.jsonl','x') as out:
 while not Path('exit').exists() and (p/'exe').resolve()==root/'study':
  for task in (p/'task').glob('[0-9]*'):
   try:
    cpu,waiting,turns=map(int,(task/'schedstat').read_text().split())
    print(json.dumps([time.time_ns(),task.name,(task/'comm').read_text().strip(),cpu,waiting,turns,task==p/'task'/p.name]),file=out)
   except (OSError,ValueError):pass
  out.flush()
  time.sleep(1)
