# 工程底座审查与修订方案 v1.0

2026-11-08，America/New_York。输入：用户提供的《Binance 高频做市：工程底座最终设计》，原文 SHA-256 `b05bc5c1b5055bb7919f29cf9c8af26419a2c8181f917781710fa7241575d171`。本文修订工程实施顺序及事实接口；与 FINAL_SYSTEM_DESIGN v2.0 配套，不删除其 UNKNOWN、风险、模型和上线验收要求。实现和验收结果以 IMPLEMENTATION_STATUS / VALIDATION_LOG 为准。

## 结论

方向可行：事实与推断分开、Diff 唯一更新普通 L2、单写入者、精确数值、原始证据、局部决策视图、因果回放，应作为冻结的合同。它不是一份已足够直接上线的完整执行设计：需要补齐资源耗尽、归档删除证明、真实应急接管、全账户对账和共享请求预算。单机地域和 2 vCPU/4 GB/80 GB 只能作为待测部署输入，不能据此证明吞吐、P99 或可盈利。

“冻结”指接口及不变量稳定；协议 schema、交易所 filters、能力、费率和依赖版本仍须变化检测、审核和重放。先完成安全工程再比较模型是依赖调整，不是证明 Hawkes/MPC 没有价值；已有模型保留为离线研究消费者。

## 必须修改的地方

| 原方案 | 修订决定与原因 |
|---|---|
| 保存全部已知价位 | 不做固定 Top N 截断；同时必须有显式内存上限。触顶时整条更新拒绝、Epoch 失效，不能静默删深层事实。价位数上限不是行情策略参数；示例值待负载测量。 |
| 覆盖区间外有更新即可使用 | 单点正数量是 KnownPositive，但不能把零星价位拼成连续覆盖。深度累计在连续覆盖边界停止，返回 uncovered，不能跨未知区间证明退出便宜。 |
| 退出累计深度就是退出价格 | 仅是 gross observed sweep；还要排除已验证自身可见量、应用交付延迟、费用、撮合消耗和冲击，不能称为可保证执行价。 |
| 同一消息重复价位“最后值覆盖” | 官方明确后到更新覆盖旧值，但没有把所有单消息冲突都定义为合法。当前单消息重复仍整批拒绝；跨消息绝对覆盖。将来放宽须有明确版本证据及反例测试。 |
| 整数一律叫 ticks/lots | 当前 Book 用显式 decimal atoms，加 tick/lot 整除校验；不偷偷改单位。公共 Trade/Mark/Index/Funding 使用独立 Exact(atoms,scale)，不套下单网格。出入模型边界继续显式转换。 |
| 四种时间通用 E/T | E 是事件时间；T 必须按消息类型命名。Mark 的 T 是 next_funding，不是 transaction。receive/apply 用同一运行的 monotonic ns；wall 用于审计。不能直接从 exchange time 相减宣称网络延迟。 |
| 按聚合消息计算成交消耗 | q/nq 分开、nq 缺失保持 None。聚合不等于原始订单次数，Trade/Ticker/Mark 都不能修改普通 Book。ADL/保险等不同范围不能拿该流当全部经济成交。 |
| 日志永久保存 | 保存政策必须由容量、成本、审计和安全要求决定；异地归档验证与恢复抽检之前不删除本地唯一证据。“压缩成功”或 S3 ETag 不足以证明原始内容完整。 |
| 有界队列只限制条数 | 还需 serialized-byte 上限；消息大小有长尾。Bootstrap、writer backlog、dedup cache、Book 各自单独定限并测量实际内存放大。 |
| 所有原始帧都 fsync | 原始采集允许有界异步记录，但必须区分 queued/durable；崩溃未封口即不完整。订单 intent/send 必须经过 durable ACK 门，不能用采集 worker 的 try_send 成功替代落盘证明。 |
| 硬盘满时仍可紧急退出 | 单独设计应急证据槽/预留介质和 fencing 接管；不能关闭 WAL 要求后发普通新单。主日志失败先停风险和续期，保留 UNKNOWN。所有介质/网络同时故障的剩余库存必须明确承认。 |
| 模型开始前先私有账本即可 | 执行安全和私有对账同步实现：共享 API 预算、倒计时、独立看门狗、reduceOnly、全部执行前缀、条件单/外部活动和干净关机都属于底座。 |
| 未来模型随意替换 | 替换须重放、特征 schema、参数暖机、校准与支持域审核；原始事实保持可复用，不允许模型释放事实层预留。 |

## 最终接口

Raw evidence：run_id、source、connection/book epoch、接收顺序、receive monotonic/wall、原文、config/schema/rules 版本。

Validated observations：Depth、AggTrade(q,nq,m,f,l,a,E,transaction T)、BookTicker(u,BBO,E,T)、Mark/Index/Funding(E,next_funding T)，以及独立的私有事实。未知关键类型/路由/产品或数值非法不进入事实状态。

Canonical facts：Book/coverage/generation + 独立 PublicFacts + 自有订单/资金账本。各源的时间回退是诊断，不用跨流 E/T 排序构造不存在的撮合全序。

Decision view：按订单/退出/压力请求提取受覆盖约束的只读状态，附依赖版本。Ticker 的 updateId 超前作为新鲜度证据，不用它补造深度。Mark/funding 观测不是已结算现金。

Replay：原接收顺序重放；schema 2 将每条 raw 与解析结果/处置/接收及 apply 时间绑定，快照另有提交点，封口核验 canonical hash。schema 1 明确保留旧的“仅 depth 验证”语义，不能伪称拥有完整公共事实校验。

Retention：已封口 WAL 才能压缩；持有独占锁，验证原 WAL、压缩 SHA-256、全量解压 SHA-256、字节数、canonical hash 和记录数。create-only 发布归档与 manifest，崩溃留下 partial 供核验，不覆盖旧证据。云端还需版本化对象、完整性校验、独立恢复证明及最小权限；本地唯一源暂不自动删除。

## 实施顺序与验收门

1. 协议/精确单位/原始数据/资源上限；快照与 Diff 首次桥接和 Epoch；先通过缺口、竞态、容量和原子性测试。
2. 公共 canonical 流、覆盖视图、确定性回放、封口/归档；跨流乱序不双计、不回填历史。加私有成交的交付交错测试。
3. 私有连接与 REST 查询重叠对账；精确订单/仓位/钱包/逐仓/收入，恢复证据核验。UNKNOWN 不因 timeout 或 not-found 自动清除。
4. 真实发送 ACK 门、全部执行前缀、共享限频、deadman、独立应急接管和减仓；注入每个持久/写 socket/ACK/成交/撤单窗口。
5. 日志分段/云归档/恢复抽检、服务运行/监控/持续负载；同时满足前四门后，才将模型工作接回执行器。
6. 样本外模型比较、shadow、经独立授权的真实小规模实验及容量/经济验证。不能按运行小时数或测试数量直接放行。

## 本轮已实现与剩余

已实现：独立公共字段解析、q/nq 与资金费时间语义、PublicFacts 去重及有限缓存、Book generation/显式 knowledge/连续覆盖 sweep、Book 容量失败关闭、schema 2 原始—canonical—快照提交—facts seal 回放、流式 WAL 读取、采集 byte budget，以及本地 zstd 归档与双哈希全量校验。新增 CLI archive-capture / verify-archive。五类指定测试均有现有或新增的合成合同覆盖，详见验证记录。

尚未完整实施：自动无缝分段与独立 S3 上传/恢复核验、云对象生命周期、生产指标导出与系统服务、真实私有连接与 REST 账户恢复、网络执行/完整风险前缀/独立应急进程、部署负载与账户实测。当前不上传、不删除原始日志、不连接账户、不发送交易；这是当前能力边界，不是最终方案删减。剩余项目必须继续实施和验收，不能称为整个修订方案已经完成。

## 核查来源与适用限度

- [Binance 本地簿](https://developers.binance.com/en/docs/products/derivatives-trading-usds-futures/websocket-market-streams/How-to-manage-a-local-order-book-correctly)：首次桥接、pu、绝对覆盖和未知价位删除。
- [REST Market Data](https://developers.binance.com/en/docs/catalog/core-trading-derivatives-trading-usd-s-m-futures/api/rest-api/market-data)：depth limit/weight 和普通/RPI 范围；这些事实仍需版本化，不写死成永恒规则。
- [Market Streams](https://developers.binance.com/en/docs/catalog/core-trading-derivatives-trading-usd-s-m-futures/api/ws-streams/market)、[Public Streams](https://developers.binance.com/en/docs/catalog/core-trading-derivatives-trading-usd-s-m-futures/api/ws-streams/public)：q/nq、Mark T、Ticker 和新增 st 字段。当前只支持经核验的 UM 类型，CM 不混入。
- [Deep limit order book forecasting](https://pmc.ncbi.nlm.nih.gov/articles/PMC12315853/)：研究数据/评估工程参考，不替代 Binance 协议。
- [LOB-Bench](https://proceedings.mlr.press/v267/nagy25a.html)：联合统计与响应验证；message-by-order/LOBSTER 不证明 L2 隐事件可识别。
- [The Market Maker's Dilemma](https://arxiv.org/abs/2502.18625)：真实 Binance 实验说明 fill 与 post-fill return 的权衡；不是本系统盈利或容量证据。原 SSRN 链接 403，改用作者 arXiv 页面核验。
