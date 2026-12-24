// Public streams only. Refuse to start any stream if clock preflight fails.
import {openSync,writeSync,closeSync} from 'node:fs'
const urls={
 book:'wss://fstream.binance.com/public/stream?streams=ethusdc@bookTicker/ethusdt@bookTicker',
 trades:'wss://fstream.binance.com/market/stream?streams=ethusdc@aggTrade/ethusdc@markPrice@1s',
 spot:'wss://stream.binance.com:9443/stream?streams=ethusdt@bookTicker/usdcusdt@bookTicker'
}
const seconds=Number(process.argv[3])
if (!process.argv[2]||!Number.isFinite(seconds)||seconds<1) throw Error("capture.mjs FILE SECONDS")
const mono=()=>Number(process.hrtime.bigint()/1000n)
const sockets=[],timers=[]
let seq=0,done=false,fd
const stamp=()=>[mono(),Date.now()]
const write=(kind,time,data)=>{if(!done)writeSync(fd,JSON.stringify([seq++,kind,...time,data])+'\n')}
async function probe(){
 const start=stamp()
 const r=await fetch('https://fapi.binance.com/fapi/v1/time',{signal:AbortSignal.timeout(8000)})
 if(!r.ok)throw Error('Clock refused '+r.status)
 const o=await r.json(),stop=stamp()
 if(!Number.isSafeInteger(o.serverTime))throw Error('Clock invalid')
 return [stop,[...start,o.serverTime]]
}
const initial=await probe()
fd=openSync(process.argv[2],'wx',0o600)
write('clock',...initial)
function stop(reason){
 if(done)return
 write('end',stamp(),reason);done=true;closeSync(fd)
 for(const t of timers)clearTimeout(t)
 for(const s of sockets)s.close()
 if(reason!=='complete')process.exitCode=1
}
process.on('SIGINT',()=>stop('interrupted'))
for(const [source,url] of Object.entries(urls)){
 const ws=new WebSocket(url);sockets.push(ws)
 ws.onmessage=e=>{const t=stamp();try{write(source,t,JSON.parse(e.data))}catch{stop('invalid '+source)}}
 ws.onerror=()=>stop('error '+source)
 ws.onclose=()=>stop('closed '+source)
}
timers.push(setInterval(()=>probe().then(r=>write('clock',...r)).catch(()=>stop('clock failure')),30000))
timers.push(setTimeout(()=>stop('complete'),seconds*1000))
