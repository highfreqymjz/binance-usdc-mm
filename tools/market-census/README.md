# market-census：公开行情普查 + 被动成交收益筛查

只读公开行情，不需要账户、不读任何密钥、不下单。Python 3.9+，只用标准库。

- `collect.py`：采集盘口快照与逐笔成交，按小时写成 gz ndjson。
- `analyze.py`：用 Kraken 研究修正后的方法算被动（maker）成交的平均收益，输出 Markdown 报告。
- `venues/kraken_futures.py`：Kraken Futures 适配器。**已对 futures.kraken.com 实网冒烟（60 秒）。**
- `venues/binance_usdm.py`：Binance USDⓈ-M 适配器。**未经实网验证**：按官方文档编写，只用文档里的响应示例做过离线测试（来源见 `tests/fixtures/SOURCES.md`）。第一次在可访问 Binance 的机器上运行时，请按下文“首次运行检查”核对。
- `dataset.py`：读取器。新格式之外，还有一个只读的旧格式读取器，用来读 2026-11-11 Kraken 普查的数据（不修改原文件）。
- `record_l2.py`：逐笔 L2 盘口与跨交易所领先信号录制器（WebSocket，见下文“L2 录制”）。需要 `websockets`（在 13.1 上测试过），其余只用标准库。
- `l2book.py`：读取 L2 录制文件，重建 Kraken Futures 和 Binance USDⓈ-M 逐笔盘口，保守估计排队位置，并输出试跑报告。

## 在一台新机器上从零运行

1. 确认这台机器能直接连到目标交易所。Binance 返回 HTTP 451（拒绝为这个 IP 提供服务）时，采集器会打印原因并以退出码 3 退出，不重试。
2. 需要 Python ≥ 3.9（`python3 --version`），不需要安装任何包。
3. 取代码，然后进入目录：`cd tools/market-census`
4. 跑离线测试，约 0.1 秒，不联网：

   ```
   python3 -m unittest discover -s tests -v
   ```

5. 先估算磁盘占用，这一步不联网：

   ```
   python3 collect.py --venue binance --estimate-only --symbols-count 30 --hours 120
   ```

6. 开始采集。建议放在 `tmux`/`screen` 或 `nohup` 里跑：

   ```
   # Binance：自动选出全部 USDC 报价、TRADING 状态的永续（来自 /fapi/v1/exchangeInfo）
   nohup python3 collect.py --venue binance --hours 120 --out data > binance.log 2>&1 &
   # 也可以指定合约
   python3 collect.py --venue binance --symbols BTCUSDC,ETHUSDC,SOLUSDC --hours 120 --out data
   # Kraken：按 24h 成交额取前 40 个永续
   nohup python3 collect.py --venue kraken --top 40 --hours 120 --out data > kraken.log 2>&1 &
   ```

7. 生成报告。采集中途也可以运行，只读不写数据：

   ```
   python3 analyze.py --data data/binance --fee-bp <你的 maker 费> --out binance_report.md --json binance_summary.json
   ```

### 断点续跑与退出

- 按 Ctrl-C 或发送 SIGTERM：采集器会做完当前这次请求，保存 `data/<venue>/state.json` 后退出。再按一次 Ctrl-C 则立即中止。
- 用同样的 `--out` 重新运行即可续跑。Binance 从上次的 aggTrade id + 1 接着翻页；Kraken 从上次的 sequence_id 接着检测缺口。`--hours` 从每次启动时重新计时。
- Binance aggTrades 只能查询最近 48 小时。停机超过约 47 小时后，再启动时会写一条缺口记录，然后从最新成交重新开始。
- 文件按“追加一个 gzip 成员”的方式写入，崩溃时最多损坏最后一段，读取器会跳过它。中断时如果已写入成交但状态还没保存，续跑后会重复写入，`analyze.py` 按成交 id 去重。

### Binance 请求权重与退避（按官方文档）

| 接口 | 权重 | 用法 |
|---|---|---|
| `/fapi/v1/exchangeInfo` | 1 | 启动时调用一次：取 USDC 永续列表，以及 `rateLimits` 里的 REQUEST_WEIGHT 上限（文档示例为 2400/分钟） |
| `/fapi/v1/ticker/bookTicker` | 单合约 2，全部 5 | 每 5 秒一次。文档说明该接口返回的 `X-MBX-USED-WEIGHT-1M` 不准确，因此忽略它 |
| `/fapi/v1/premiumIndex` | 单合约 1，全部 10 | 每 5 秒一次，取 mark、index、资金费 |
| `/fapi/v1/aggTrades` | 20 | 每合约按 `fromId = 上次 id + 1`、`limit=1000` 连续翻页；返回满 1000 条时立即再取 |

- 默认只用上限的 50%（`--weight-frac 0.5`）。本地按分钟记账，同时读取响应头 `X-MBX-USED-WEIGHT-1M`；如果头里显示同一 IP 已用量超过预算（例如别的程序也在用这个 IP），就等到下一分钟再发。
- 418/429：按 `Retry-After` 等待；没有这个头时，429 等 60 秒、418 等 120 秒；连续发生时每次翻倍，最长 3 小时。403（WAF）、5xx 和网络错误按指数退避。451 直接退出。
- 30 个合约时，盘口每分钟约用 180 权重，剩下的预算可供每分钟约 51 次 aggTrades 请求，即每个合约约 35 秒轮到一次，每次最多 1000 条。只要单个合约每 35 秒的成交不超过 1000 条（约 29 条/秒），就能实时跟上；超出时连续翻页追赶，不会丢，只是延迟变大。是否真的连续，以报告第 0 节的 id 缺口表为准。

### 首次运行检查（Binance 适配器未经实网验证）

1. 先跑 `--hours 0.05`，查看日志里的 `requests / throttled / errors` 计数。
2. 检查 `data/binance/exchangeInfo-*.json` 里的 `rateLimits`，以及选中的合约是否符合预期。
3. 运行 `python3 analyze.py --data data/binance --no-rules --out smoke.md`，第 0 节应显示“带 id”等于成交数、id 缺口为 0。
4. 抽查几笔 `trades-*.ndjson.gz` 的 `side`：`m=true` 表示买方是 maker，此时 taker 方向记为 `sell`。如果交易所实际字段与文档不一致，先修适配器，再开始长时间采集。

## 磁盘与时长

- 新格式下每条盘口记录约 55 B（gzip 后），每笔成交约 40 B。30 个合约采 5 天、盘口 5 秒一次，盘口约 0.15 GB；成交量取决于市场活跃度，按每合约每小时 3000 笔估算约 0.4 GB。建议预留 ≥ 2 GB。可用磁盘低于 `--min-free-gb`（默认 2 GB）时，采集器会自动停止。
- 采集器每 10 分钟打印一次实际写入速度和剩余时间内的预计用量。
- 旧 Kraken 普查约 16 小时用了约 149 MB，原因是它对约 300 个合约都保存了完整 ticker；新格式只保存选中合约的必要字段。
- **建议至少连续采集 3–5 天**，覆盖亚洲、欧洲、美洲时段和至少一个周末；最好再覆盖一次资金费结算和一次大幅波动。少于 72 小时时，报告第 0 节会给出警告。

## 怎么读报告

- **第 0 节 数据完整性**：先看这一节。“id 缺口/缺失 id”表示漏抓的成交（Binance 用 aggTrade id，Kraken 用 sequence_id；强平等非普通成交只用来检查连续性，不计入成交）。“回补成交”指 Kraken 在缺口出现后从 executions 接口补回的成交，这些成交没有 sequence_id，所以缺口仍会列出。旧格式数据没有 id，只能列出旧采集器的“漏抓标记”。
- **主指标**：触价口径、每个 taker 订单、60 秒、扣费后、样本外（后 40% 时间）的均值 ± 5 分钟块聚类标准误。300 秒作为另一个参考。
- **保守穿价口径**：在每个快照的买一和卖一挂单，只有对手价“穿过”我们的价格才算成交。它比触价口径悲观，两者之间大致就是排队位置的影响范围。
- **打平所需 maker 费** = 扣费前均值。为负，表示需要这么多返佣才能打平。第 3 节的费率表支持负费率（`--fees 2,1,0,-0.5,-1,-2`）。
- **规则搜索**：分位点、规则选择和 OLS 都只在训练段（前 60% 时间）上完成，然后在样本外做 Holm 校正。训练段“显著”的规则数量要和纯随机的预期（约 2.3%）比较。
- 加权口径诊断只用来说明名义加权会被扫单深层成交推高，不作为结论依据。

## 能下和不能下的结论

能下：
- 在样本覆盖的时段和合约上，“随便挂在买一、卖一的被动单”平均是赚还是亏，以及在给定费率下是否显著为负（排除型结论）。
- 每个合约的打平费率，以及在什么返佣水平下平均被动成交才可能转正。
- 规则搜索没有找到样本外可复现的条件，这本身也是结论：在该数据上，简单条件筛选救不了平均被动成交。

不能下：
- “某合约或某条规则能赚钱”。正值只说明它是候选：没有模拟自己的排队位置、延迟、撤单、库存上限、对冲和平仓成本、资金费，也没有考虑自己下单对市场的影响。
- 样本外通过 Holm 的规则，在更长的样本上能否复现，需要用新的数据重新检验。不能用同一段数据反复挑选规则。
- 对样本没有覆盖的时段、波动状态，以及其他交易所、其他费率档位，都不能外推。
- Binance 部分在实网验证之前，任何数字都只来自离线测试，不能作为 Binance 的结论。
- Binance 的 aggTrades 会把 100 ms 内同价、同方向的成交合并，所以 Binance 的“每个 taker 订单”只是近似，和 Kraken 的口径不完全相同。
- Binance 文档说明 aggTrades 里含有与 RPI（Retail Price Improvement）挂单的成交，而且没有标记区分（`nq` 是不含 RPI 的数量）。如果 `bookTicker` 不包含 RPI 挂单（这一点没有核实，需要在实网上确认），就可能出现成交价优于所见买一、卖一的情况，触价和穿价口径都会受影响。本工具目前没有使用 `nq` 剔除 RPI 成交；实网数据到手后，要先看这类成交占多少。

## 文件格式

见 `venues/common.py` 顶部说明。`<out>/<venue>/` 目录下有：`book-YYYYMMDD-HH.ndjson.gz`、`trades-…`、`gaps-…`、`state.json`，以及启动时保存的 `exchangeInfo-*.json` 或 `instruments-*.json`。

## 复算 2026-11-11 Kraken 研究（只读旧数据）

```
python3 analyze.py --legacy-kraken ~/Projects/kraken-census/data --until 1794412800 --fees 2,1,0,-1 --out cutoff.md --json cutoff.json
```

`--until 1794412800`（2026-11-11 16:00 UTC）对应研究当时冻结数据的时间点。结果对比写在 `docs/KRAKEN_PASSIVE_EDGE_STUDY_20261111.md` 的“复算”一节。

## 已执行的验证（2026-11-11）

- 离线单元测试：`python3 -m unittest discover -s tests -v`，在 Python 3.9.6 上 36 个测试全部通过。覆盖内容：两个适配器的解析、aggTrades 翻页不漏不重与续跑、id 缺口记录、418/429/451/403/5xx 退避、权重预算，以及 analyze 在手工小数据集上的每个数（可以手算核对）。
- Kraken 实网冒烟（只访问 futures.kraken.com 公开接口）：
  - 60 秒、10 个合约：56 次请求，0 错误，1185 笔成交，id 无缺口。
  - 4.5 分钟、6 个合约：99 次请求，0 错误，1489 笔成交。期间 PF_XBTUSD 出现 1 个 5 笔的 sequence 缺口，已从 executions 接口回补 5 笔；`analyze.py` 在新格式数据上出了报告。
  - Ctrl-C 退出后续跑：状态保存正确，续跑后 id 连续。这次测试发现了“续跑后第二次轮询会重复写入”的问题，已修复并加了回归测试。
- Binance：**没有发出任何请求，未经实网验证。**

## L2 录制（record_l2.py / l2book.py）

之前的研究只有 5 秒一次的买一/卖一快照，无法还原排队位置和第 2–5 档，也没有跨交易所信号。这个录制器在一个进程里同时录三路**公开**行情，不认证、不带密钥、不下单，User-Agent 为 `market-census/0.2 (public market data research)`：

| 代号 | 来源 | 端点 | 频道 | 默认品种 |
|---|---|---|---|---|
| `kf` | Kraken Futures | `wss://futures.kraken.com/ws/v1`；启动时调一次 REST `/derivatives/api/v3/instruments`（存到 `meta/`） | `book`（快照+增量）、`trade`、`ticker`（含 markPrice、index、funding_rate、relative_funding_rate）、`heartbeat` | PF_XBTUSD、PF_ETHUSD、PF_SOLUSD、PF_XRPUSD、PF_ZECUSD、PF_HYPEUSD、PF_NEARUSD、PF_XMRUSD（上限 8 个） |
| `cb` | Coinbase Exchange | `wss://ws-feed.exchange.coinbase.com` | `ticker`、`matches`、`heartbeat`（都不需要认证；`level2` 需要认证，不用） | BTC-USD、ETH-USD、SOL-USD、XRP-USD |
| `ks` | Kraken 现货 | `wss://ws.kraken.com/v2` | `ticker`（`event_trigger: bbo`，买一卖一一变就推）、`trade`（带最近 50 笔快照）、`book`（深度 10，`--no-ks-book` 可关） | BTC/USD、ETH/USD、SOL/USD、XRP/USD |

PF_ZECUSD、PF_HYPEUSD、PF_NEARUSD 是 2026-11-11 普查里“一次轮询 100 笔全是新成交”次数最多的三个合约（即最活跃、旧采集器漏得最多）；PF_XMRUSD 是研究里唯一一个样本内为正的规则一半收益的来源。用 `--kf`、`--cb`、`--ks` 换品种（逗号分隔，空串关闭该来源）。

协议细节以官方文档为准，2026-11-13 读取：
- Kraken Futures：https://docs.kraken.com/exchange/api-reference/futures-websocket/book 、…/trade 、…/ticker 、…/heartbeat ，https://docs.kraken.com/exchange/guides/futures/websockets
- Kraken 现货 v2：https://docs.kraken.com/exchange/api-reference/spot-websocket-v2/ticker 、…/trade 、…/book 、…/heartbeat 、…/ping 、…/status ，https://docs.kraken.com/exchange/guides/websockets/book-checksum-v2 ，https://docs.kraken.com/exchange/guides/websockets/introduction
- Coinbase：https://docs.cdp.coinbase.com/exchange/websocket-feed/overview 、…/channels 、…/rate-limits

文档示例存成了测试夹具，来源见 `tests/fixtures/SOURCES.md`。

### Binance USDⓈ-M 来源（`bn`，默认关闭）

`--bn BTCUSDC,ETHUSDC` 或 `--bn default`（BTCUSDC、ETHUSDC、SOLUSDC、XRPUSDC、BNBUSDC、DOGEUSDC、BTCUSDT、ETHUSDT）开启。**这台 Mac 访问 Binance 返回 451，不要在这里运行**；只在允许连接 Binance 的服务器上用。不带密钥。

- WebSocket 分两条连接，记成两个来源：`bn` 连 `wss://fstream.binance.com/public/stream`，每个品种订阅 `@depth@100ms`、`@bookTicker`；`bm` 连 `wss://fstream.binance.com/market/stream`，订阅 `@aggTrade`、`@markPrice@1s`。各发一条 `SUBSCRIBE`，期望 1 个确认（`{"result":null,"id":1}`）；其他回复记为 `sub_error`。`bm` 检查每个品种的 aggTrade id `a` 逐条加 1，跳号写 `gap`（`kind=agg_trade_id`）。
- 连续性：每条 `depthUpdate` 的 `pu` 必须等于同品种上一条的 `u`，否则写 `gap`（`kind=depth_pu`），并请求新快照。重连后从头计算。
- REST 深度快照（`/fapi/v1/depth?limit=1000`）由一个后台线程取：每条连接第一条增量之后、每次缺口之后，以及每 `snap_every_s`（默认 900 秒）一次。成功时写 `snapshot` 标记，带品种 `s`、取回时刻 `sw`/`sm` 和原文 `body`；失败写 `snapshot_failed`，30 秒后重试。
- 交易所时间：`data.E`（毫秒），用于接收延迟；`depthUpdate`、`aggTrade` 参与延迟重连判断。

`l2book.BNReplay` 按官方文档“How to manage a local order book correctly”重建盘口：盘口无效期间的增量先缓存；`snapshot` 标记（lastUpdateId = L）载入盘口后，丢掉 u < L 的增量，第一条处理的增量必须 U ≤ L ≤ u，否则记 `bridge` 并等下一个快照；之后每条 `pu` 必须等于上一条 `u`，否则记 `gap`；数量是绝对值，0 删除该价位。盘口有效时到达的周期快照不用于重建，只作为 `check` 事件：若最后处理的 u 恰好等于它的 L，就逐档比较。`connect`/`disconnect`/`clock_jump` 让所有盘口失效。

为什么分两条连接：2026-11-13 的服务器样本 `bn-20261113-03-r1794538881`（5.2 分钟，8 个品种）是用旧版在 `wss://fstream.binance.com/stream` 上一条连接订阅全部四种流录的，订阅得到了确认，但样本里只有 `depthUpdate` 和 `bookTicker`，**没有一条 `aggTrade` 或 `markPriceUpdate`**。官方文档的盘口流页面只列出 `/public` 路由；仓库生产代码（`crates/exchange-connectors/src/lib.rs` 的 `public_websocket_routes`）按文档把 aggTrade 和 markPrice 放在 `/market`。改成两条连接后**还没有在实网上验证**，第一次在服务器上运行时先确认 `bm` 文件里确实有这两类消息。盘口用 `BNReplay(iter_records(root, "bn"))` 重建；成交和 mark 在 `bm` 文件里。

### 启动

```
cd tools/market-census
python3 -m unittest discover -s tests          # 离线测试，不联网，约 1 秒
python3 record_l2.py --duration 3m --out ~/Projects/kraken-census/l2/trial   # 试跑
python3 l2book.py report ~/Projects/kraken-census/l2/trial                  # 试跑报告（Markdown）
python3 l2book.py report ~/Projects/kraken-census/l2/trial 1794530127       # 只看某一次运行
```

`--duration` 接受 `180`、`3m`、`120h`、`1d`，`0`（默认）表示一直录到 Ctrl-C/SIGTERM。默认输出目录是 `~/Projects/kraken-census/l2/`。

### 后台长时间运行

这台 Mac 会睡眠、会带出门，长时间录制最好放在服务器上（只需要 Python 3.9+ 和 `websockets`）：

```
cd tools/market-census
mkdir -p ~/Projects/kraken-census/l2
nohup python3 record_l2.py --duration 120h --out ~/Projects/kraken-census/l2 \
  > ~/Projects/kraken-census/l2/record.log 2>&1 &
echo $! > ~/Projects/kraken-census/l2/record.pid
# 停止（会刷盘并写结束标记）：
kill -TERM "$(cat ~/Projects/kraken-census/l2/record.pid)"
```

在 Mac 上可以加 `caffeinate -i` 防止空闲睡眠（合盖仍会睡眠；睡眠唤醒后录制器会写 `clock_jump` 标记并重连，睡眠期间的数据没有）：

```
nohup caffeinate -i python3 record_l2.py --duration 120h --out ~/Projects/kraken-census/l2 \
  > ~/Projects/kraken-census/l2/record.log 2>&1 &
```

日志每 60 秒打印一行：每个来源的每秒消息数、累计缺口数、重连数、接收延迟均值和最大值。可用磁盘低于 `--min-free-gb`（默认 2 GB）时自动停止。

### 磁盘占用（按试跑外推）

| 试跑 | kf | cb | ks | 合计 |
|---|---|---|---|---|
| 2026-11-13 00:24 UTC，60 秒冒烟 | 109 MB/h | 5 MB/h | 19 MB/h | 约 132 MB/h |
| 00:30 UTC，3 分钟（较平静） | 151 MB/h | 14 MB/h | 33 MB/h | 约 198 MB/h |
| 00:35 UTC，3 分钟（行情活跃，kf 5448 条/秒） | 387 MB/h | 35 MB/h | 74 MB/h | 约 496 MB/h |

即每天约 3–12 GB，5 天（120 h）约 16–60 GB。量几乎都来自 Kraken Futures 的逐笔盘口增量，和行情活跃度成正比；只有 3 次几分钟的样本，长时间的平均值会不同。要省空间就减少 `--kf` 合约数。

### 数据格式

`<out>/<src>/<src>-YYYYMMDD-HH-r<run>.ndjson.gz`，每行一个 JSON，gzip，按本机墙钟的 UTC 小时滚动；`run` 是启动时的 epoch 秒。每次启动都写新文件，不追加到旧运行的文件，所以一次崩溃截断的文件不会挡住后面的数据。写入时每秒做一次 gzip 同步刷新，进程被杀时最多丢最后一秒，读取器会跳过截断的尾部。

- 数据行：`{"c":连接序号,"w":墙钟纳秒,"m":单调钟纳秒,"r":<原始消息>}`。`r` 后面是交易所发来的文本**原样**嵌入（不重新序列化，所以 Kraken 现货的 `0.00000000` 这类尾零保留下来，校验和才能复算）。原始消息含换行时改用 `"rs":"<字符串>"`。
- 标记行：`{"c","w","m","mk":类型, ...}`，类型有：
  - `start`（版本、品种、URL、UA、pid）、`end`（原因、统计）；
  - `connect`、`subscribe_sent`、`subscribed`（全部订阅确认已收到）、`disconnect`（原因、连接时长）、`reconnect_wait`（退避秒数）；
  - `gap`：`kind` 为 `book_seq` / `book_no_snapshot`（kf 盘口 seq 跳号）、`trade_seq` / `trade_seq_reconnect`（kf 成交 seq）、`trade_id` / `trade_id_reconnect`（cb、ks 成交 id）、`heartbeat_trade_missing`（cb 心跳里的 last_trade_id 一个心跳周期后仍没收到）、`book_checksum`（ks CRC32 不符）；
  - `resync`：盘口缺口后对该品种退订再订阅，取新快照（同一品种 10 秒内最多一次）；
  - `stale`（30 秒没有任何消息）、`ack_timeout`（15 秒内没收齐订阅确认）、`lag`（接收延迟持续 10 秒超过 5 秒，见下）、`lag_check_disabled`、`clock_jump`、`stall`（进程暂停或事件循环卡住 3–30 秒，见下）、`crashed`（某一路的录制任务异常退出）、`out_of_order`（cb 序号倒退）、`sub_error`（交易所返回错误）、`rejected`（握手 HTTP 4xx）。
- `meta/kf-instruments-r<run>.json`：Kraken Futures 合约元数据（tick size、合约乘数等），每次启动存一份。

### 健壮性

- 断线自动重连：指数退避 1、2、4…秒，上限 60 秒，±20% 抖动；连接稳定 60 秒后退避清零。Kraken 文档说明 Cloudflare 对同一 IP 约 10 分钟 150 次连接尝试会封 10 分钟，这个退避远低于该频率。
- 握手返回 HTTP 4xx（含 429）：该来源本次运行内停止，不重试，写 `rejected` 标记；其余来源继续，全部被拒时进程退出，退出码 4。
- 心跳与保活：WebSocket 协议层每 20 秒 ping 一次（Kraken Futures 文档要求至少每 60 秒 ping）；Kraken Futures 订阅 `heartbeat` 频道；Coinbase 订阅 `heartbeat` 频道，并用它的 `last_trade_id` 检查 matches 是否丢消息（文档说明 matches 可能丢）；Kraken 现货的心跳在订阅后自动推送，另外每 30 秒发一次应用层 `ping`（文档说明约 1 分钟无活动会断开）。
- 接收延迟过大就重连：第一次 3 分钟试跑中，Kraken Futures 的第一条连接从开始就越来越慢，延迟在 80 秒内涨到 30 秒，最后 WebSocket keepalive 超时断开；重连后的新连接延迟中位数约 55 ms。本机处理能力不是瓶颈（离线回放每秒约 16 万条）。所以录制器用 book/trade/heartbeat/match 的交易所时间戳计算接收延迟，持续 10 秒超过 5 秒就写 `lag` 标记并重连（ticker 不参与，它的时间戳可能是最后一笔成交的时间）。如果连续 3 条连接从第一条消息起就落后，更可能是本机时钟不准，就停止这项检查并写 `lag_check_disabled`。
- 睡眠唤醒：看门狗每秒比较墙钟和单调钟的增量。macOS 上单调钟在睡眠时不走、墙钟照走，两者差超过 2 秒，或者事件循环卡住超过 30 秒，就写 `clock_jump` 并让所有连接重连、重新订阅。如果两个钟一起走、只是看门狗晚醒了 3 秒以上（进程被 SIGSTOP、换页、虚拟机暂停），就只写 `stall` 标记（带暂停时长），不重连：审查时用 `kill -STOP` 暂停 20 秒实测，TCP 缓冲了这段数据，三路的序号、校验和都没有缺口，但这段时间里消息的接收时间晚了最多约 20 秒，做领先研究时要按 `stall` 标记剔除。原来的版本对这种暂停不写任何标记。任何一路的录制任务异常退出会写日志和 `crashed` 标记，退出码 5，不再被静默吞掉。
- SIGINT/SIGTERM：关闭连接，写 `disconnect` 和 `end` 标记，关闭 gzip 文件。

### 读取与重建（l2book.py）

```python
from l2book import iter_records, list_files, KFReplay, estimate_many, iter_quotes_trades
rep = KFReplay(iter_records(root, "kf"), symbols={"PF_XBTUSD"})
for ev in rep:                       # 按录制顺序
    if ev.kind in ("snapshot", "delta") and rep.valid[ev.s]:
        bids, asks = rep.books[ev.s].top(5)     # 每个事件之后的前 5 档
    elif ev.kind == "trade":
        ev.d["price"], ev.d["qty"], ev.d["side"]   # side 是 taker 方向
```

- 盘口：`book_snapshot` 是全量盘口（试跑中 PF_XBTUSD 买卖各一千多档）；每条 `book` 增量给出某一档的**绝对**数量，0 表示删除。每个品种的 `seq` 必须逐条加 1（试跑中快照 seq 为 S 时第一条增量是 S+1）。跳号、重连、`clock_jump`、`resync` 之后该品种标记为无效，忽略增量，等下一个快照。
- 成交：按 `uid` 去重（每次连接 `trade_snapshot` 会重发最近 100 笔）；快照里第一次出现的成交标 `snap=True`，可能早于录制开始。
- `iter_quotes_trades(root, src)`：把三路数据统一成 `("quote"|"trade", 品种, 交易所纳秒, 墙钟纳秒, 单调钟纳秒, 字段)`，供领先-滞后研究用。Coinbase `match` 的 `side` 是 maker 方向（文档），这里翻成 taker 方向。
- `KrakenSpotBook`：Kraken 现货深度 10 盘口和 CRC32 校验（要用 `parse_float=Decimal` 读原文）。

#### 排队估计的假设（QueueEstimate / estimate_queue / estimate_many）

故意按对我们不利的方式处理：

1. 我们的单是假想的，不在行情里，也不改变别人的行为；下单延迟不建模（在事件发生的那一刻就算挂上）。
2. 挂单时，该价位上看得到的量全部排在我们前面。
3. 前面的量只因两件事减少：我们这一侧在我们价位上的成交；以及不可能来自我们后面的撤单。某价位的减少如果在 2 秒（本机接收时间）内对不上成交，就算撤单，先从我们后面的量里扣，只有超出后面总量的部分才从前面扣。分不清是谁撤的，就按最坏情况算。
4. 新增的量排在我们后面。
5. 只有成交能让我们成交：在我们价位上、超过前面剩余量的成交才分给我们（最多到我们的数量）；价格穿过我们的成交（比如卖单成交价低于我们的买价）算我们全部成交。盘口只是交叉而没有成交，不算成交。
6. 成交和它引起的盘口减少来自两个频道。第二次试跑里，两者的交易所时间戳基本相同（PF_XBTUSD 中位数差 2 ms），但盘口增量通常先到，成交消息要晚到最多约 0.75 秒（本机接收时间，p1 约 −740 ms）。所以配对窗口用接收时间（默认 2000 ms）。如果用交易所时间的短窗口，盘口减少会在成交消息到达之前就被当成撤单，同一笔量会被算两次，结果偏乐观（有测试覆盖这种情况）。窗口内“后面的量”可能暂时被低估。
7. 估计中途遇到缺口或重连，就以 `book_invalid` 结束；结束时还没配上成交的减少直接丢掉，不算撤单。
8. 只算交易所时间晚于挂单时刻的成交。成交消息比盘口增量晚到，挂单时盘口里通常已经扣掉了那笔量，再把晚到的成交算一次会让前面的量少算两次（审查时发现，已修正，有测试）。
9. 只算 `type` 为 `fill` 或 `liquidation` 的成交；`block`（大宗）和 `termination` 不经过盘口，不影响排队，也不会让我们成交（文档 futures-websocket/trade）。

### 试跑结果（2026-11-13 00:30 和 00:35 UTC，各 3 分钟，本 Mac，家庭网络）

数据在 `~/Projects/kraken-census/l2/trial/`，两次运行分别是 `r1794529799`、`r1794530127`。

| 指标 | 第 1 次 | 第 2 次 |
|---|---|---|
| kf 消息数/秒 | 2019（含延迟累积段） | 5448 |
| cb 消息数/秒 | 80.5 | 192.7 |
| ks 消息数/秒 | 312.5 | 736.9 |
| 缺口（三路合计） | 0 | 0 |
| 重连 | kf 1 次（keepalive ping 超时，起因见上） | 0 |
| kf 盘口重建：增量数 / seq 跳号 / 结算后交叉 | 360,980 / 0 / 0 | 974,115 / 0 / 0 |
| kf ticker 买一卖一与重建盘口一致（到达时） | 1539/1539 = 100% | 2051/2051 = 100% |
| 同上，±1 秒交易所时间内 | 99.94% | 100% |
| ks 盘口 CRC32 逐条校验 | 45,340 条全部一致 | 102,602 条全部一致 |

交易所时间戳的字段与精度：
- kf：book 是 `timestamp`，trade、ticker、heartbeat 是 `time`，都是整数毫秒。
- cb：`time`，ISO-8601，微秒；heartbeat 的 `time` 是整秒。
- ks：每个 data 元素的 `timestamp`，RFC3339，微秒。心跳没有时间戳。

第 2 次试跑的接收延迟（本机墙钟 − 交易所时间戳，ms）。这个数包含本机和交易所之间未知的时钟偏差，所以三路之间只能比较分布形状和相对大小，不能当作单向网络延迟：

| 来源/类型 | p10 | p50 | p90 | p99 |
|---|---|---|---|---|
| kf book | 49.5 | 58.6 | 118 | 158 |
| kf trade | 53.1 | 118 | 532 | 725 |
| kf ticker | 63.4 | 128 | 578 | 886 |
| cb match | 20.4 | 46.0 | 221 | 401 |
| cb ticker | 20.5 | 46.1 | 222 | 401 |
| ks book | 61.8 | 109 | 306 | 570 |
| ks ticker | 64.5 | 123 | 353 | 634 |
| ks trade | 67.6 | 151 | 384 | 506 |

kf 成交消息比同一事件的盘口增量晚到，所以 kf trade 的延迟尾部明显比 book 长。Coinbase 从这台机器看延迟最低（中位约 46 ms），Kraken 两路中位约 60–150 ms。做领先-滞后时应以交易所时间戳为主，用接收时间做“当时能看到什么”的约束。

在第 2 次试跑上，`estimate_many` 每 5 秒在买一、卖一各挂一个最小数量、持有 60 秒（只用来检验工具能跑通，不是研究结论）：PF_XBTUSD 60 个里 53 个成交，其中 52 个是价格穿过；PF_ETHUSD 48 个成交，全部是穿过。也就是说，在这么短的样本里，排在最后的单很少是靠队列被吃到而成交的。

### 已知局限

- Kraken Futures 的 v1 WebSocket 文档标明正在废弃，可用到 2027-03-01。之后要改用 Unified WebSocket（`wss://uws.kraken.com/v2/public`，`asset_class: derivatives`），这里还没有实现。
- 接收时间是 asyncio 协程拿到消息时取的，晚于网卡收到的时间，包含 websockets 库解压、解帧和三路共用一个事件循环的排队时间。本机时钟和交易所时钟的偏差没有测量（没有做 NTP 偏差记录）。
- Coinbase `ticker` 只在成交时推送，不是每次买一卖一变动都推；不认证就拿不到 `level2`。文档里的 `level2_batch` 不需要认证，但这里没有录。Coinbase 的 matches 丢消息只能检测，不能补回。
- 盘口缺口后的退订再订阅（`resync`）和 4xx 处理只在假传输层测试过；两次试跑没有出现缺口。睡眠唤醒检测也只用假时钟测过，没有在真实睡眠上验证。
- 同一小时里多次运行的文件按运行先后读，不按时间合并；跨小时是按时间顺序的。
- 排队估计不处理隐藏单、冰山单、自成交防护等交易所内部细节；“穿价即全部成交”不看穿价成交的数量；也没有模拟我们自己下单、撤单的延迟。
- 试跑只有 3 次、每次几分钟，消息率、磁盘占用、延迟分布都可能随时段和行情变化很大。

### 已执行的验证（2026-11-13）

- 2026-11-13 补充：Binance 来源和 `BNReplay` 的 13 个离线测试（订阅消息、确认与错误、首条增量触发快照并原样保存 body、`pu` 缺口与重新取快照、快照失败 30 秒后重试、周期快照、重连清零、真实 DOGEUSDC 片段的快照衔接与 bookTicker 一致、缓存衔接、缺衔接后恢复、周期快照核对、重连失效）。全部离线，没有连接 Binance。
- 离线单元测试 `python3 -m unittest discover -s tests`：Python 3.9.6 上 73 个测试全部通过（原 36 个 + `tests/test_l2.py` 37 个，其中 7 个是审查时按变异测试补的）。新增部分覆盖三家文档示例的解析、Kraken 现货校验和指南示例（3310070434）、盘口重建与 ticker 一致、结算后不交叉、缺口与重连后等快照、成交去重、6 个手算排队例子，以及假传输层下的重连、跨连接成交缺口、睡眠唤醒（墙钟跳 1 小时）、静默断开、429 不重试、盘口缺口后发 resync、接收延迟过大重连。
- 实网：一次 20 秒协议探测、一次 60 秒冒烟、两次 3 分钟试跑，只连上面三个公开端点和 Kraken Futures 的公开 instruments 接口，没有遇到 4xx 或限速。
