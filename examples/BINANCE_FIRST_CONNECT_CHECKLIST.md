# Binance USDⓈ-M 首次连接与动态事实验收

首次连接先冻结合约、时段、tick/lot、费率来源及其有效期，记录深度、Trades 覆盖、源时钟与请求余量。后续用同一组身份关联历史订单和实时决策。

本清单是[最终设计](../docs/FINAL_SYSTEM_DESIGN.md) 在目标 Linux 主机上的**真实事实检查**。不授予真实交易权限，不是新测试框架，不使用假订单/假账户/PnL。目标是独立单交易对 USDC 线性永续实例；`BTCUSDC` 仅为命令示例。

## 0. 身份与环境

- [ ] 主机、网络出口/区域、账户资格符合 Binance 适用规定；451/403 等拒绝必须锁定，不通过代理/换域名规避。
- [ ] 记录本次 commit/binary hash、主机时钟、CPU/ABI、访问范围（public/read-only/authorized Real）、symbol、开始/结束时间。
- [ ] 公开检查阶段不设置交易凭据；所有输出脱敏，绝不保留 API secret、签名 URL 或私有 listenKey。
- [ ] 所有 REST 的响应与实际时间附 raw hash、来源、单位、接口版本、成功/缺失及有效性，不用文档样例替代真实响应。

## 1. 公开市场事实（无需账户密钥）

```sh
cargo build --locked --release -p exchange-connectors
BIN=target/release/exchange-connectors
$BIN --venue binance --environment live --symbol BTCUSDC query server-time --state-dir /tmp/mm-check
$BIN --venue binance --environment live --symbol BTCUSDC query instruments --state-dir /tmp/mm-check
$BIN --venue binance --environment live --symbol BTCUSDC query book --state-dir /tmp/mm-check
$BIN --venue binance --environment live --symbol BTCUSDC query mark --state-dir /tmp/mm-check
```

对实际输出逐项记录：

- [ ] `exchangeInfo` 恰好识别目标 `TRADING/PERPETUAL` USDC 线性产品，`PRICE_FILTER`、`LOT_SIZE`、`MIN_NOTIONAL`、支持的订单类型/TIF/价格限制/订单数和请求窗口都从**实际响应**读取；如果字段缺失，则阻断依赖该字段的动作。
- [ ] `serverTime` 与本机收发边界能够约束时钟偏差，交易所毫秒精度不当作精确单向网络延迟。
- [ ] 快照 `lastUpdateId` 与 depth 增量序列、`pu`、epoch 桥接严格连续；缺口使 Book 失效而不是静默接下去。BBO 来自有效订单簿，bookTicker 不覆盖缺口。
- [ ] `aggTrade` 与 `markPrice` 确实收到目标数据类型，记录连接来源和时间；不能因为订阅成功就声称后续标记完整。ordinary/RPI 相关数量字段保留正确语义。
- [ ] mark、index、reference、Funding 指标分别保存，资金费时间字段不解释为成交时间。
- [ ] 记录本机 `t_receive` 和解析/Book/观测时间差、连续数据的 P50/P95/P99/P99.9、缺口和覆盖。当前目标值属于工程目标，不是本次实测。
- [ ] 本次只读可用不表示自有 queue/fill、Cancel/ACK、账户费率、资金规模、盈利已验证。

## 2. 只读账户事实（必须另获合法账户读取授权）

- [ ] `commissionRate` 实际 `makerCommissionRate/takerCommissionRate`，记录获取及有效期；按实际有符号 Maker/Taker 费率计算净权益，并核对经营授权。不能假定历史宣传、测试夹具或静态配置费率。
- [ ] 账户 One-way、Single-Asset、Isolated、Auto-Add-Margin、杠杆和实际 bracket；与风险委托/交易能力合同一致。
- [ ] 账户/逐仓余额、实际已持有仓位、Margin、Funding/Income、实际费用资产；不同真实账务字段不能重复叠加。
- [ ] 全部普通、适用 Algo/条件活动订单与历史成交；缺失/分页/私有流延迟保留 Unknown，不能用空响应假定零仓位。
- [ ] 私有流能按当前 Binance 实际协议订阅、续期、接收、恢复；缺口触发新风险关闭和受控对账。
- [ ] 权限、请求预算/IP/账户订单计数/量化规则从真实范围确定；普通请求不得侵占撤单、查询和 dead-man 的保护余量。
- [ ] 无账户写权限时不得探测 `countdownCancelAll`、真实下单、撤单、改单或减仓。只读检查不证明这些写操作可用。
- [ ] 未来经用户批准 Real 时，委托需声明**绝对截止 T、终端处置 g、方向及明确授权的限制、已存在和在途订单共同可达敞口及独立学习损失预算**；正常新风险必须合法 Post-only Maker，只读阶段记录实际账户模式和可见规则。终点后仅在处置授权范围内选择主动或被动减仓，保留残仓义务。
- [ ] 市场/Hawkes 与通知延迟的前瞻评分不能替代自身订单未成交/部分 Fill/主动取消删失、Fill 条件价格与全体库存/财富/资金风险的实际动作资格；不允许用 Shadow 报价触达冒充真实 Fill。

- [ ] 实时预热启动和持续在线校准可观察；已持久化的参数、统计、水位及待成熟标签重启后恢复，缺口重新在线识别。记录前瞻评分、公共/自身覆盖、参数与策略发布身份；不以固定预热时长代替就绪。Shadow 不产生自身 Fill 证据，Real 识别另需独立授权及可执行风险保护。

## 3. Real 与故障保护独立验收（此处不授权）

用户另行明确批准账户、symbol、动作、资本授权/最大损失、风险偏好及明确的可选敞口限制与退出策略后，按 [OPERATIONS.md](../docs/OPERATIONS.md) 实施。主动减仓权限生效后，核验该账户的 reduceOnly、IOC 限价、拒单和部分成交核账。必须真实证据确认持续自身订单反馈进入校准、更新模型和策略资格；另确认：交易所 countdownCancelAll 首单前激活、watchdog fenced 接管、主动 Cancel All 及适用条件单核验、私有成交与 UNKNOWN/WAL、实际残仓/费用/退出及安全重启。没有证据时不允许把 Shadow 提升为 Real。

## 4. 验收记录

每项填写 `PASS / FAIL / NOT_RUN / UNIDENTIFIED`，附 commit SHA、实际 API 响应证据、receive 时间、数量/费率原始单位、模型版本、错误报告、未覆盖情况与人工审核。**任何 NOT_RUN 不能写成通过；不要添加 CI、虚拟执行或模拟利润来补这个空缺。**
