from pathlib import Path
import csv,json,statistics
root=Path(__file__).resolve().parent
def load(s):return json.loads((root.parent/(root.name+'-'+s+'.json')).read_text())
def save(name,h,rows):
 with (root/(name+'.csv')).open('w',encoding='utf-8-sig',newline='') as f:
  w=csv.writer(f);w.writerow(h.split());w.writerows(rows)
d=load('source');data=load('coverage');r=data['run'];windows=sorted(data['windows'])
a,b,c,t=[r[k] for k in ('authorized_ns','bid_resting_ns','ask_resting_ns','both_resting_ns')]
if len(windows)!=18 or any(r[k] for k in ['both_resting_ns','both_present_ns']) or sum(x[2]+x[3] for x in windows)!=b+c:raise ValueError('运行不一致')
save('双边运营窗口','结束ns 授权ns 买在簿ns 卖在簿ns 双侧在簿ns 双侧存在ns 两侧空ns 库存绝对值手纳秒 期末库存手 停止且持仓ns',windows)
orders=[]
for k,v in d['commands'].items():
 if v['sent_ns'] and 'Post' in v['action'] and v['status']=='Confirmed':
  p=v['action']['Post'];orders.append((p['key']['id'],p['side'],v['sent_ns'],v['receipt']['effective_ms'],k))
orders.sort(key=lambda x:x[2])
fillrows=[];q=0;cy=0;spans=[]
for f in d['fills']:
 oid=f['managed_order_id'];tm=f['execution_ms'];side=f['side'];book=d['bookings'][str(f['id'])][0]
 if not q:cy+=1;start=book;opened=tm
 q+=side*f['quantity']
 def after(sign):
  nxt=next((x for x in orders if x[1]==sign and x[0]!=oid and x[3] is not None and x[3]>tm),None)
  return [nxt[0],nxt[3]-tm] if nxt else [None,None]
 fillrows.append([cy,oid,side,tm,book,q,'无',*after(side),*after(-side),*(after(-1 if q>0 else 1) if q else [None,None])])
 if not q:spans.append((book-start,tm-opened))
save('逐笔补单','周期 订单 方向 成交ms 入账ns 成交后库存手 本地确认对侧 同侧下一单 同侧生效等待ms 对侧下一单 对侧生效等待ms 减仓侧下一单 减仓侧生效等待ms',fillrows)
save('逐单双侧','命令 订单 方向 发送ns 生效ms 本地已确认对侧 上一确认订单 上单方向',[[k,i,s,send,eff,'无',*(orders[n-1][:2] if n else [None,None])] for n,(i,s,send,eff,k) in enumerate(orders)])
# Each selected window only has reverse-side quotes during its inventory cycle.
rows=[]
for i,(lo,hi,col) in enumerate([(7,8,2),(9,11,3),(13,13,2),(16,16,3)]):
 ns,ms=spans[i];covered=sum(x[col] for x in windows[lo-1:hi])
 rows.append([i+1,ms,ns/1e9,covered/1e9,(ns-covered)/1e9,covered/ns,lo,hi])
save('反向覆盖','周期 交易所持仓ms 本地入账跨度秒 反向确认秒 估算无反向秒 估算覆盖率 窗口起 窗口止',rows)
print(rows)
print(a/1e9,(b+c)/1e9,(b+c)/a,(a-b-c)/1e9,1-(b+c)/a)
print(sum(x[3] for x in rows),sum(x[2] for x in rows),sum(x[3] for x in rows)/sum(x[2] for x in rows))
for j in (8,10,12):
 v=[x[j] for x in fillrows if x[j]!=None];print(len(v),statistics.median(v),max(v))
