import asyncio,json,time,websockets,urllib.request
async def run():
 q=asyncio.Queue(65536)
 async def read(route):
  async with websockets.connect("wss://fstream.binance.com/"+route) as s:
   async for line in s:
    q.put_nowait((time.monotonic_ns(),time.time_ns(),line,json.loads(line)['data']))
   raise EOFError()
 def snap():
  return urllib.request.urlopen('https://fapi.binance.com/fapi/v1/depth?symbol=ETHUSDC&limit=1000',timeout=10).read().decode().strip()
 async def calibrate():
  def sample():
   start=time.time_ns()
   with urllib.request.urlopen("https://fapi.binance.com/fapi/v1/time",timeout=10) as reply:
    server=json.loads(reply.read())['serverTime']
   return start,server,time.time_ns()
  with open('clock.tsv','x',buffering=1) as out:
   while True:
    try: print(*await asyncio.to_thread(sample),file=out)
    except Exception as exc: print(type(exc).__name__,file=out)
    await asyncio.sleep(30)
 async with asyncio.TaskGroup() as g:
  jobs=[g.create_task(read(r)) for r in ('public/stream?streams=ethusdc@depth@100ms/ethusdc@bookTicker','market/stream?streams=ethusdc@aggTrade/ethusdc@markPrice@1s')]
  async def depth():
   while True:
    m,w,l,d=await asyncio.wait_for(q.get(),15)
    if d['e']=='depthUpdate':return l,d
  jobs.append(g.create_task(calibrate()))
  await depth()
  while True:
   body=await asyncio.to_thread(snap)
   cut=json.loads(body)['lastUpdateId']
   l,d=await depth()
   while d['u']<cut:l,d=await depth()
   if d['U']<=cut:break
  open('bridge','x').write(body+'\n'+l+'\n');print(body,flush=True); print(l,flush=True)
  end=time.monotonic()+180
  with open('wire.tsv','x',buffering=1) as f, open('stream.jsonl','x') as raw:
   while time.monotonic()<end:
    m,w,l,d=await asyncio.wait_for(q.get(),15)
    print(m,w,l,sep='\t',file=raw)
    k=d['e']
    a=[d[i] for i in 'baBA'] if k=='bookTicker' else [0]*4
    t=[int(d['m']),d['p'],d['q'],d.get('nq','-')] if k=='aggTrade' else [0,0,0,'-']
    print(m,w,d.get('T',d['E']),k,*a,*t,file=f)
    print(l,flush=True)
  for job in jobs:job.cancel()
asyncio.run(run())
