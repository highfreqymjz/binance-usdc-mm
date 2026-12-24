# ETHUSDC 外部参考价研究

2026-12-23。全部为只读研究，不加载密钥，无发单或部署。旧带已做过多项研究。protocol.md 为第一轮规则，额外加入 seven、second、native、core7，在线岭回归和同期限成交条件分解属探索性。没有进行多重比较修正。

## 可复现数据

本目录三份 2026-12-22 日档及校验文件来自 https://data.binance.vision/data/ ，路径为 futures/um/daily/aggTrades/ETHUSDT/ETHUSDT-aggTrades-2026-12-22.zip，spot/daily/aggTrades/ETHUSDT/ETHUSDT-aggTrades-2026-12-22.zip 和 spot/daily/aggTrades/USDCUSDT/USDCUSDT-aggTrades-2026-12-22.zip。本地增加 futures- 或 spot- 前缀。SHA256 逐个核对官方 .CHECKSUM。现货微秒，永续毫秒，按交易时间严格截断。源录制均使用同级目录的 wire10.tsv、stream.jsonl、clock.tsv、data10/stages.tsv、data10/visibility.tsv。0/1/2 为 seven/second/native，其他编号对应 core。dev/early 为0,1,2,3,5,6，late 为7,8,9，next 为10至14。只有前两组有匹配的外部日档。next 只检验同机记录的目标自身、指数和标记价。既有资料不具备真正同步的 ETHUSDT 行情，无法证明真实先后关系。

在当前目录运行
```sh
python3 prepare.py
python3 build.py 0 1 2 3 5 6 7 8 9 10 11 12 13 14
python3 score.py
python3 adverse.py
python3 online.py
node --check capture.mjs
python3 -B smoke.py
```

## 口径

变价、同价100ms抽样及同价普通成交按本地处理完成时间触发。前缀时钟探针下界再减假设25、100、250ms后取严格更早的外部成交。对 FX 同样处理。此延迟不能保证等于当时可见时间。无完整历史外部盘口，最新成交含买卖跳动且可能陈旧。目标到达时间取前缀时钟上界加5或20ms。盘口严格同侧同价，普通量 nq 排队，切点与首次共同变价同毫秒不计。深度取切点快照，恰有更新取前一及同毫秒最大值。每次14手，每手0.001 ETH，每tick 0.01 USDC/ETH。共同变价后双流均确认才允许按另一侧连续价格代排队减仓，余量可能小于真实交易最小量。无真实回报、冲击、撤单推进、穿价或资金费。未平仓按共同流末尾中价标记。每个独立账户严格串行，完成退出代确认前不复用资金。空仓无成交也等入场代确认。

summary/detail 为分组和逐带。perp、spot 为 ETHUSDT 永续/现货除以 USDCUSDT，减 ETHUSDC 中价后去掉30秒指数均值。Move 为参考价1秒变化，moment 为目标自身1秒变化，local 为目标自身30秒均值减中价。index、mark 用同带已到达的指数和标记价做同样去基差。阈值绝对值大于2 tick，方向为正买负卖。signed250、signed1s 为从到达上界起的有向中价变化。T1、per60、net60 为按成交手计的首变价与其后60秒标记价值，观察期不足不纳入。诊断可重叠。posted之后为独立串行账户，金额 USDC，fee05 扣换手0.5bp，net 再扣每手²秒0.005 tick·手，不代表真实账户费率，wins 为 net 严格为正的录制数。adverse 中 meanLot1s 为按最终成交手加权的到达后一秒变化，部分成交可能在这之后。fromFill1s 从每笔代理成交价到成交后一秒末中价，按成交手加权，未考虑实际退出或费用。

online_all/online 仅使用封口后数据，每秒更新岭回归，单位阵初始化，逐带重置，无离线拟合。local 基准为250ms、1秒动量及30秒目标偏离，index 追加指数和标记价偏离，数字表示追加两个市场的动量和去基差偏离，指定假设延迟。move 预测到达后一秒中价变化，按后续明确越过终点的变价确认时间成熟。all 和 filled 对同一预测在全样本及按成交量加权重评，账户相同，不能加总。fill 仅对穿透量更新，目标为首次共同变价每成交手毛值，决策选正分较高一侧。gainPct 是相对 local 平方误差和的下降百分比。ledger 仅为固定规则的命中周期。所有净值均为研究代理。

## 同机接收验证

仅适用于具备合法公开行情服务访问的环境。此次本机实时接口返回地区限制，未采集线上帧。不要绕过服务限制。capture.mjs 采用 Node 24 内置 WebSocket，先检查公开时钟，然后订阅两份永续 BBO、目标普通聚合成交和标记价、两份现货 BBO。以本机回调单调时钟排序，非网卡硬件时间。写入独占新文件，断线失败不拼接。live.py 读取完整记录，并拒绝明显的时钟冲突、序列问题和不完整收尾。仅在目标触发点使用已到达外部报价。live_score.py 产生固定规则表。离线 smoke.py 合成占位参考帧仅验证文件接口与时间顺序，不能当真实跨市场证据。
```sh
node capture.mjs session.ndjson 1800
python3 -B live.py session.ndjson session
python3 -B live_score.py session
```
