# market-census：公开行情普查 + 被动成交收益筛查

只读公开行情，不需要账户、不读任何密钥、不下单。Python 3.9+，只用标准库。

- `collect.py`：采集盘口快照与逐笔成交，按小时写成 gz ndjson。
- `analyze.py`：用 Kraken 研究修正后的方法算被动（maker）成交的平均收益，输出 Markdown 报告。
- `venues/kraken_futures.py`：Kraken Futures 适配器。**已对 futures.kraken.com 实网冒烟（60 秒）。**
- `venues/binance_usdm.py`：Binance USDⓈ-M 适配器。**未经实网验证**：按官方文档编写，只用文档里的响应示例做过离线测试（来源见 `tests/fixtures/SOURCES.md`）。第一次在可访问 Binance 的机器上运行时，请按下文“首次运行检查”核对。
- `dataset.py`：读取器。新格式之外，还有一个只读的旧格式读取器，用来读 2026-11-11 Kraken 普查的数据（不修改原文件）。

## 在一台新机器上从零运行

1. 确认这台机器**合法、直接**可访问目标交易所。Binance 对受限地区返回 HTTP 451，采集器会打印原因并以退出码 3 退出。不要用代理或 VPN 绕过。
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

- 离线单元测试：`python3 -m unittest discover -s tests -v`，在 Python 3.9.6 上 34 个测试全部通过。覆盖内容：两个适配器的解析、aggTrades 翻页不漏不重与续跑、id 缺口记录、418/429/451/403/5xx 退避、权重预算，以及 analyze 在手工小数据集上的每个数（可以手算核对）。
- Kraken 实网冒烟（只访问 futures.kraken.com 公开接口）：
  - 60 秒、10 个合约：56 次请求，0 错误，1185 笔成交，id 无缺口。
  - 4.5 分钟、6 个合约：99 次请求，0 错误，1489 笔成交。期间 PF_XBTUSD 出现 1 个 5 笔的 sequence 缺口，已从 executions 接口回补 5 笔；`analyze.py` 在新格式数据上出了报告。
  - Ctrl-C 退出后续跑：状态保存正确，续跑后 id 连续。这次测试发现了“续跑后第二次轮询会重复写入”的问题，已修复并加了回归测试。
- Binance：**没有发出任何请求，未经实网验证。**
