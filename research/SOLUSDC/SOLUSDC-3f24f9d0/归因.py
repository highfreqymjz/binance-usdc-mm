import csv,json,collections,bisect
from pathlib import Path
from decimal import Decimal as D
from datetime import datetime,timezone
root=Path(__file__).resolve().parent
read=lambda key:json.loads((root.parent/('SOLUSDC-3f24f9d0-'+key+'.json')).read_text())
d=read('source'); suffix=read('suffix')
def save(name,headers,rows):
 with (root/(name+'.csv')).open('w',encoding='utf-8-sig',newline='') as f:
  w=csv.writer(f);w.writerow(headers.split());w.writerows(rows)
def dt(a,b):return D(a-b)/10**6 if a and b else None
def utc(t):return datetime.fromtimestamp(t//1000,timezone.utc).strftime('%H:%M:%S.')+str(t%1000).zfill(3)
fills=[];cycles=[];mos=[];lots=collections.deque();pairs=[]
byorder=collections.defaultdict(list)
ticks=[(t,b+a) for t,c,h,b,a in suffix['bbo'] if not h and c==1 and b>0 and a>b]
times=[t for t,m in ticks]
q=cash=0
for t in d['fills']:
 oid=t['managed_order_id'];sg=t['side'];v=sg*t['quantity'];p=t['price'];at=t['execution_ms']
 byorder[oid].append(t)
 if not q:start=at;peak=0;first=oid;n=0
 cycle=len(cycles)+1
 book,gross,fee=d['bookings'][str(t['id'])]
 if fee or gross!=-v*p*10**14 or not t['maker']:raise ValueError('现金不符')
 n+=1;left=abs(v)
 while left and lots and lots[0][0]!=sg:
  side,px,rem,entry,ts=lots[0];z=min(left,rem)
  pairs.append([cycle,entry,oid,z,px/100,p/100,(at-ts)/1000,D(side*z*(p-px))/10000])
  left-=z;lots[0][2]-=z
  if not lots[0][2]:lots.popleft()
 if left:lots.append([sg,p,left,oid,at])
 q+=v;cash-=v*p;peak=max(peak,abs(q))
 fills.append([cycle,t['native_trade_id'],oid,utc(at),at,book,sg,v/100,p/100,q/100,D(gross)/10**18,0,None,None,None])
 for h in (10,50,100,500,1000,2000,5000,10000,20000,30000,60000):
  target=at+h;j=bisect.bisect_right(times,target)-1
  ok=0<=j<len(times)-1
  m=D(ticks[j][1])/200 if ok else None
  mos.append([oid,at,h,target,times[j] if ok else None,target-times[j] if ok else None,m,sg*(m-D(p)/100) if ok else None,None,'同连接最后可见盘口' if ok else '目标时刻未覆盖'])
 if not q:
  cycles.append([cycle,first,oid,utc(start),utc(at),n,peak/100,(at-start)/1000,None,None,D(cash)/10000])
  cash=0
if q or sum(x[-1] for x in cycles)*10**18!=d['run']['trading_cash_change_18'] or sum(x[-1] for x in pairs)!=sum(x[-1] for x in cycles):raise ValueError('未闭合')
save('成交','周期 成交ID 订单 UTC 成交ms 本地入账ns 方向 带符号SOL 成交价 成交后SOL 现金USDC 费用 成交中价 价差收益 成交前变化',fills)
save('归零周期','周期 起始订单 归零订单 开始UTC 结束UTC 成交数 峰值SOL 时长秒 价差USDC 持有USDC 交易盈亏USDC',cycles)
save('反向释放','周期 原单 反向单 配对手数 开仓价 释放价 持有秒 配对损益USDC',pairs)
save('Markout','订单 成交ms 窗口ms 目标ms 盘口ms 盘口年龄ms 中价 MO每SOL A每SOL 证据',mos)
commands=[];posts=[];curves=[];sizes=[];dispatch={str(x['command']):x['mono_ns'] for x in d['dispatch']}
for k,v in d['commands'].items():
 op,a=next(iter(v['action'].items()));oid=a['key']['id'];r=v['receipt'];x=d['decisions'].get(k,{})
 ack=d['ack'].get(k);send=v['sent_ns'];cut=v['cut_ns'];ts=byorder[oid];actual=sum(t['quantity'] for t in ts)
 commands.append([k,op,oid,v['status'],r['outcome'],x.get('ingress_receive_ns'),cut,x.get('elapsed_ns'),x.get('applied_at_ns'),v['created_ns'],v['attempted_ns'],send,r['placed_ms'],r['effective_ms'],ack,dispatch.get(k),dt(send,cut),dt(ack,send),r['filled'],actual])
 if op!='Post':continue
 side=int(a['side']<0);size=a['lots'];scan=x.get('scan') or {};e=scan.get('evidence') or {};opening=e.get('opening') or {}
 cap=opening.get('capacity_lots',[None,None])[side];diagnostic=suffix['quotes'].get(k) or {}
 score=x.get('chosen',{}).get('score',{}).get('lower')
 audits=scan.get('positive_audits') or []
 winner=next((y for y in audits if y['utility_pico'][0]==round(score*1e12) and y['plan'][side*2+1]==size and y['plan'][(1-side)*2]==-1),{})
 def pico(key,i):
  arr=winner.get(key)
  return D(arr[i])/10**12 if arr and arr[i]!=None else None
 pred=diagnostic.get('maker_notional')
 if pred is not None:pred=round(pred/(a['price']/10000),9)
 source='WAL名义额反算' if pred is not None else None
 if pred is None and winner and opening and e['weighted_paths']==1:
  service=opening['service'][side][winner['plan'][side*2]-1]
  if service and not service['unknown_paths'] and service['max_lots']>=size:
   pred=size*pico('fills_pico',side);source='单路径足量服务×成交概率'
 h=(e.get('clocks_ns') or [None,None])[1]
 posts.append([k,oid,v['status'],a['side'],a['price']/100,size,actual,ts[0]['execution_ms'] if ts else None,cap,size/cap if cap else None,e.get('weighted_paths'),h,pico('fills_pico',side),pred,pico('cash_pico',3),pico('utility_pico',0),diagnostic.get('release_wait_seconds'),pico('cash_pico',11),pico('execution_pico',4),source,None])
 if winner:
  same=[row[side*2+1] for row,val in zip(scan['candidates'],scan['candidate_values_pico']) if val and row[side*2]==winner['plan'][side*2] and row[(1-side)*2]==-1]
  service=(opening.get('service') or [[],[]])[side][winner['plan'][side*2]-1] if opening else {}
  flat=bool(opening and len(x['prepared_command_ids'])==1)
  sizes.append([k,oid,size,cap,max(same+[size]),size if cap==size else None,(service or {}).get('max_lots'),size if flat else None,2*size if flat else None,None,pico('execution_pico',4),D(winner['hold_exposure_pico'])/10**12 if winner.get('hold_exposure_pico') is not None else None])
  for row,val in zip(scan['candidates'],scan['candidate_values_pico']):
   if val and row[side*2]==winner['plan'][side*2] and row[(1-side)*2]==-1:
    z=row[side*2+1];curves.append([k,oid,z,size,cap,D(val[0])/10**12,D(val[1])/10**12,(pico('utility_pico',0)-D(val[1])/10**12)/(size-z) if size!=z else None])
save('命令时序','命令 类型 订单 状态 回报 行情接收ns 决策切面ns 耗时ns 应用ns 创建ns 尝试ns 发送ns 入簿ms 生效ms ACK接收ns 派发结束ns 切面到发送ms 发送到ACK毫秒 回报已成手数 最终成交手数',commands)
save('订单预测','命令 订单 状态 方向 价格 手数 最终成交手数 成交ms 侧容量手数 容量比 路径数 H纳秒 预测成交概率 预测手数 预测现金USDC 相对Keep效用 预测释放等待秒 预测剩余手数 条件完全释放概率 预测量来源 加一手边际风险',posts)
save('数量审计','命令 订单 选中手数 侧容量 同价已估值最大手数 可证明最大合法手数 路径最大服务手数 额外反向预留手数 含预留总手数 预留金额USDC 条件完全释放概率 持有期暴露手方秒',sizes)
save('同价数量曲线','命令 订单 候选手数 选中手数 侧容量 现金USDC 效用增量 至选中点每手割线',curves)
save('Unknown','留存决策原因 次数',d['unknown'].items())
print(cycles,pairs,[x for x in mos if x[6]!=None])
print([(x[1],x[12],x[13],x[6]) for x in posts if x[12]!=None])
print('timing',[(x[2],x[16],x[17]) for x in commands if x[17]!=None])
lifecycle=[]
for row in posts:
 k,oid,status,side,px,size,actual,execution=row[:8]
 if status!='Confirmed':continue
 cmd=d['commands'][k];receipt=cmd['receipt'];effective=receipt['effective_ms']
 ts=byorder[oid]
 booking=d['bookings'][str(ts[0]['id'])][0] if ts else None
 cancels=[(i,y) for i,y in d['commands'].items() if y['action'].get('Cancel',{}).get('key',{}).get('id')==oid]
 sent=[(i,y) for i,y in cancels if y['sent_ns'] is not None]
 last=sent[-1][1] if sent else {}
 wait=execution-effective if execution and effective else None
 paired=[x for x in pairs if x[1]==oid]
 cohort=next((x[0] for x in fills if x[2]==oid),None)
 h=row[11]
 view='无预测'
 if h:
  if wait is not None:view='入簿后H内成交' if wait*10**6<h else '入簿后H外成交'
  else:view='撤单截尾，终态未成交'
 opening=(d['decisions'].get(k,{}).get('scan') or {}).get('evidence',{}).get('opening') or {}
 touch=opening.get('touch_ticks')
 edge=side*(D(sum(touch))/200-D(str(px))) if touch else None
 lifecycle.append([k,oid,side,px,size,cmd['sent_ns'],effective,receipt['placed_ms'],d['ack'].get(k),actual,execution,wait,booking,
 '|'.join(i for i,y in cancels),'|'.join(i for i,y in sent),last.get('sent_ns'),dt(booking,last.get('sent_ns')),
 '撤单回报已全成' if sent and actual else '全成' if actual else '未成交',cohort,
 '|'.join(str(x[2]) for x in paired),sum(x[-1] for x in paired) if paired else None,
 row[12],row[13],row[14],row[15],h,view,edge])
save('订单生命周期','挂单命令 订单 方向 价格 手数 发送ns 生效ms 交易所放置ms ACK本地ns 终态成交手数 成交ms 生效到成交ms 入账ns 撤单意图 已发撤单 最后撤单发送ns 该次发送到入账ms 结果 归零周期 FIFO反向单 原单配对净额USDC 预测概率 预测手数 预测现金USDC 相对Keep效用 H纳秒 入簿后观察 决策毛边际每SOL',lifecycle)
