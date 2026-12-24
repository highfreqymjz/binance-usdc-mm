import urllib.request,json,time,pathlib
with open('clock.tsv','x',buffering=1) as f:
 while not pathlib.Path('exit').exists():
  try:
   a=time.time_ns()
   with urllib.request.urlopen('https://fapi.binance.com/fapi/v1/time',timeout=10) as r:
    b=json.loads(r.read())['serverTime']
   print(a,b,time.time_ns(),file=f)
  except Exception as exc:print(type(exc).__name__,file=f)
  for _ in range(30):
   if pathlib.Path('exit').exists():break
   time.sleep(1)
