// Node 22+. Public market data only. stdout is the research JSONL protocol.
// Preserve original decimal strings and 64-bit identifiers without re-encoding.
import { setTimeout as sleep } from 'node:timers/promises';
import { once } from 'node:events';

const [symbol, timeoutArg, bytesArg] = process.argv.slice(2);
const timeout = Number(timeoutArg), capacity = Number(bytesArg);
if (!/^[A-Z0-9_]+$/.test(symbol ?? '') || ![timeout, capacity].every(n => Number.isSafeInteger(n) && n > 0)) {
  throw Error('usage: node public_feed.mjs SYMBOL transport_timeout_ms max_buffer_bytes');
}
const pair = symbol.toLowerCase();
const routes = [
  'public/stream?streams=' + pair + '@depth@100ms/' + pair + '@bookTicker',
  'market/stream?streams=' + pair + '@aggTrade/' + pair + '@markPrice@1s'
];
const snapshot = 'https://fapi.binance.com/fapi/v1/depth?symbol=' + symbol + '&limit=1000';
process.stdout.on('error', e => process.exit(e.code === 'EPIPE' ? 0 : 1));

async function session() {
  const links = [], timers = [], pending = [];
  let queued = 0, ready = false;
  let wake;
  const abort = new AbortController();
  const fail = cause => abort.abort(cause);
  const send = line => {
    if (abort.signal.aborted) return;
    if (typeof line !== 'string' || /[\r\n]/.test(line) || !line.startsWith('{')) {
      return fail(Error('invalid public packet'));
    }
    const size = Buffer.byteLength(line) + 1;
    if (queued + size + process.stdout.writableLength > capacity) return fail(Error('public input overflow'));
    if (ready) process.stdout.write(line + '\n');
    else { queued += size; pending.push(line); wake?.(); }
  };
  try {
    await Promise.all(routes.map(async (route, i) => {
      const ws = new WebSocket('wss://fstream.binance.com/' + route);
      links.push(ws);
      const arm = () => {
        clearTimeout(timers[i]);
        timers[i] = setTimeout(() => fail(Error('public stream timeout')), timeout);
      };
      arm();
      ws.onerror = () => fail(Error('public socket error'));
      ws.onclose = () => fail(Error('public socket ended'));
      ws.onmessage = e => { if (!abort.signal.aborted) { arm(); send(e.data); } };
      await once(ws, 'open', {signal: abort.signal});
    }));
    // Match native integer IDs without converting u64 through Number.
    const id = (line, key) => {
      const digits = line.match(new RegExp('"' + key + '" *: *([0-9]+)'))?.[1];
      if (!digits) throw Error('missing sequence ' + key);
      return BigInt(digits);
    };
    let cursor = 0;
    const depth = async () => {
      while (true) {
        if (abort.signal.aborted) throw abort.signal.reason;
        if (cursor === pending.length) {
          const waiting = Promise.withResolvers();
          wake = waiting.resolve;
          await waiting.promise;
          continue;
        }
        const line = pending[cursor++];
        if (line.includes('@depth@')) return line;
      }
    };
    abort.signal.addEventListener('abort', () => wake?.(), {once:true});
    await depth();
    while (!ready) {
      const res = await fetch(snapshot, {redirect:'error', signal:AbortSignal.any([abort.signal,AbortSignal.timeout(timeout)])});
      if (!res.ok) throw Object.assign(Error('snapshot HTTP ' + res.status), {fatal:true});
      const body = (await res.text()).trim();
      const cut = id(body, 'lastUpdateId');
      let bridge;
      do { bridge = await depth(); } while (id(bridge,'u') < cut);
      if (id(bridge,'U') > cut) continue;
      ready = true;
      queued = 0;
      send(body);
      send(bridge);
      for (; cursor < pending.length; cursor++) send(pending[cursor]);
    }
    pending.length = 0;
    if (!abort.signal.aborted) await once(abort.signal, 'abort');
    throw abort.signal.reason;
  } finally {
    fail(Error('closing public input'));
    for (const timer of timers) clearTimeout(timer);
    for (const ws of links) ws.close();
  }
}
for (;;) {
  try { await session(); }
  catch (e) {
    console.error(e.message);
    if (!process.stdout.write('disconnect\n')) await once(process.stdout, 'drain');
    if (e.fatal) { process.exitCode = 1; break; }
    await sleep(timeout);
  }
}
