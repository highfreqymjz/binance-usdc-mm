from report import *
S=[x for x in csv.DictReader(open(P/'summary.csv')) if x['design']=='join' and x['sample'] in ['end','serial','h60'] and x['policy'] in ['T1','T2','T3','floor']]
M=[x for x in csv.DictReader(open(P/'recovery.csv')) if x['side']=='both']
html="""<!doctype html><html lang=zh><meta charset=utf-8><meta name=viewport content="width=device-width,initial-scale=1"><title>ETHUSDC 库存退出</title>
<style>body{background:#f7f6f1;max-width:990px;margin:32px auto;padding:0 18px;color:#153841;font:15px/1.6 system-ui;font-variant-numeric:tabular-nums}section{padding:20px;background:white;border-radius:10px;margin:16px 0;border:1px solid #dfe5df}h1,h2{margin:0}h2{font-size:19px}small,p{color:#536569}b{color:#01786e}.controls{display:flex;flex-wrap:wrap;gap:12px}select,input{font:inherit;padding:6px;display:block;max-width:170px}table{width:100%;text-align:right;border-collapse:collapse}td,th{padding:6px;border-bottom:1px solid #e4e9e8}td:first-child,th:first-child{text-align:left}section{overflow:auto}svg{min-width:520px;width:100%;display:block}.loss{color:#bc4b32}.gain{color:#007e68}</style>
<b>ETHUSDC　/　CORE 8–12</b><h1>库存退出能收回首次成交损失吗？</h1><p>双侧各 14 手 · 展示队尾 · 1 手 = 0.001 ETH · 每个入口成交手，以 tick 计</p>
<div class=controls><label>录制<select id=run><option value=0>五轮合并</option><option>8</option><option>9</option><option>10</option><option>11</option><option>12</option></select></label><label>口径<select id=scope><option value=end>独立起点至录制末</option><option value=h60>统一 60 秒</option><option value=serial>逐笔不重叠</option></select></label><label>每笔费率（bp）<input id=fee type=number value=0 step=.1></label><label>风险率 κ（tick/手/秒）<input id=risk type=number value=0 min=0 step=.005></label></div>
<section><h2>退出方式的经济结果</h2><div id=table></div><p>未退出库存按终点中价盯市。费用只对已成交名义额收取，风险调整扣除 κ × 平方库存秒 / 2。参数为情景假设，不是账户实收费用。分轮串行策略的进入机会不同。</p></section>
<section><h2>T2 持仓损益分解</h2><div id=bars></div><small>入口价差和首次跳动合计为首次成交毛标记。终点残余项仅计第二跳之后尚未释放部分的中价漂移。</small></section>
<section><h2>若原库存保持不变，首次变价后会恢复吗？</h2><div id=curve></div><small>固定使用有完整 60 秒窗口的入口，不随上方退出方式改变。数值为相对首次变价的额外变化，正值有利。各点按事件或时间标签等间距展示。</small></section>
<p>T1 在入口可确认后尝试反向退出。T2 和 T3 分别还需等第二和第三次变价可见。成本线只在反向最优价不差于入口价格时挂单。公开服务不能识别真实私人订单，重叠起点不可累加为账户损益。</p>
<script>
const S=DATA,M=MARK,el=x=>document.getElementById(x),fmt=x=>(+x).toFixed(3)
function draw(){
let k=el('run').value,scope=el('scope').value,f=Number(el('fee').value),r=Math.max(0,Number(el('risk').value)),rows=S.filter(x=>x.run==k&&x.sample==scope),t=rows.find(x=>x.policy=='T2')
el('table').innerHTML='<table><tr><th>规则</th><th>完成 / 起点</th><th>每手平方库存秒</th><th>毛标记</th><th>风险调整后</th></tr>'+rows.map(x=>{let n=+x.gross+2*f*(x.cost_halfbp-x.gross)-.5*r*x.area;return '<tr><td>'+(x.policy=='floor'?'成本线':x.policy)+'</td><td>'+x.completed+' / '+x.n+'</td><td>'+fmt(x.area)+'</td><td>'+fmt(x.gross)+'</td><td class='+(n<0?'loss':'gain')+'>'+fmt(n)+'</td></tr>'}).join('')+'</table>'
let vals=['width','jump','second','drift','spread','residual'].map(c=>+t[c]),nm=['入口价差','首次中价变化','第二次变价','已退出部分后续漂移','反向 Maker 价差','残余盯市漂移'],max=Math.max(...vals.map(Math.abs),.1)
el('bars').innerHTML='<svg viewBox="0 0 840 224"><path stroke="#ccd7d8" d="M460 0V220"/>'+vals.map((v,i)=>{let b=255*v/max;return '<text x="0" y="'+(24+36*i)+'">'+nm[i]+'</text><rect x="'+(460+Math.min(0,b))+'" y="'+(8+36*i)+'" width="'+Math.abs(b)+'" height="19" fill="'+(v<0?'#bc4b32':'#007e68')+'"/><text x="825" text-anchor="end" y="'+(24+36*i)+'">'+fmt(v)+'</text>'}).join('')+'</svg>'
let m=M.find(x=>x.run==k),a=['hop2','hop3','100','250','500','1000','2000','5000','10000','30000','60000'],v=a.map(c=>+m[c]),hi=Math.max(0,...v),lo=Math.min(0,...v),Y=x=>25+120*(hi-x)/(hi-lo)
el('curve').innerHTML='<svg viewBox="0 0 840 190"><path stroke="#415a64" d="M0 '+Y(0)+'H840"/>'+v.map((x,i)=>'<rect x="'+(20+76*i)+'" y="'+Y(Math.max(0,x))+'" width="42" height="'+Math.abs(Y(x)-Y(0))+'" fill="'+(x<0?'#bc4b32':'#007e68')+'"/><text text-anchor="middle" x="'+(41+76*i)+'" y="'+(Y(x)+(x<0?17:-6))+'">'+x.toFixed(2)+'</text><text text-anchor="middle" x="'+(41+76*i)+'" y="183">'+(i<2?'第'+(i+2)+'跳':a[i]/1000+'s')+'</text>').join('')+'</svg>'
}
document.querySelectorAll('input,select').forEach(e=>e.oninput=draw);draw()
</script></html>"""
(P/'index.html').write_text(html.replace('=DATA','= '+json.dumps(S)).replace('=MARK','= '+json.dumps(M)))
