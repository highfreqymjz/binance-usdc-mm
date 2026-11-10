# 执行基础设施故障验收（2026-11-08）

状态：本地安全合同已实现并通过本文列出的合成故障注入；整个生产执行基础设施仍处于实现中，未完成端到端验收。真实资金实验必须先完成相应执行安全；无资金的数学与公开数据研究按唯一总设计 Q0–Q2 推进。本文是既有执行验收记录，不是第二设计规范。

## 本轮文件与接口

- `src/safety.rs`：策略之外的健康许可、deadman 代际/确认/过期、共享损失/试验/保证金预留及应急动作状态机。
- `runtime.rs`：安全事件进入原 WAL；配置一次性安装，不能运行中撤掉。安全模式使用带单调时间的 SendAttemptAt，旧 SendAttempt 仅保留给既有离线场景。Prepare 和发送均检查安全许可；Cancel 不因损失、模型、私有健康或 deadman 失效被拦截。
- `DurableEngine::observe_health`：将已验证 Book 的 symbol、epoch、sequence、tradable 状态与健康证据对齐；不匹配即持久 trip。原始流适配器必须及时调用此接口或提交 SafetyTrip，不能在已断流时继续制造新健康时间戳。
- `PrepareReduce`：只能由已触发的独立安全路径准备；等待旧挂单终态/UNKNOWN 解析，基于已记录仓位和合法 MARKET 数量产生相反方向订单，并持久标记 reduce_only_orders。它不依赖策略预测、健康报价许可或 deadman 续期。发送前再次检查仓位、证据和规则版本。
- `journal.rs`：通过实际 append 代码的可替换写入端注入短写和 fsync 失败；生产端仍是持有独占锁的 File。

健康证据中的账户资源、组件有效期，以及风险预留金额必须来自后续经过验证的账户/健康/风险适配器；结构字段不是交易所证据验证器。有限风险预留与 mark 财富停止线不构成所有未来市场路径的绝对损失保证。已有全部订单事实/资金处理继续使用原有精确单位。

## 已覆盖故障

| 对象 | 注入 | 检查的不变量 |
|---|---|---|
| L2 | 序列缺口、旧 epoch、畸形/交叉批次、有限 coverage 丢失 | 不提交部分批次；失效后不授予报价许可；旧策略心跳不能解除 trip |
| 本地命令 | 旧代际 ACK、冲突重复、撤单拒绝、改单拒绝、累计与逐笔不一致 | 旧回报不能覆盖新命令；拒绝撤单不释放剩余量；不虚构成交 |
| 账本 | 迟到/重复/冲突费用、现金 ID 冲突、整数溢出 | 数量与费用各记一次；失败原子不变 |
| WAL | 每个字节处短写、完整帧后 fsync 失败、发送记录逐字节崩溃截断 | 失败不返回持久 ACK、不提交内存发送；写者 poisoned；残缺日志不静默截断 |
| UNKNOWN | 持久发送后 ACK 前崩溃、重复退出尝试 | 全额保留可能剩余量；恢复后不得按目标重发 |
| 健康 | 公共/私有/策略/账户/传输分别过期，错误规则/序列，逐仓资源不足 | 禁止新增和 deadman 续期；取消通道可用 |
| 时钟 | 回退，拒绝请求后再回退，准备与发送之间过期 | 不能复活旧许可；发送按实际传入的单调时间重检 |
| deadman | 未确认续期、旧代际、错误倒计时、延迟 ACK、进程重启 | 不把 UNKNOWN 当已续期；重启丢弃旧健康和旧 timer 许可；计时到期不释放订单预留 |
| 风险 | 多单共享超额、UNKNOWN 释放请求、利润/重启/心跳、重复试验扣费 | 损失/试验/保证金预留合计；已消耗预算不自动重置；试验 ID 去重 |
| 应急 | 主策略失效、发送后崩溃、部分退出、未知外部仓位、dust、能力未核验 | 先撤/查，再 reduceOnly；不重复未知退出；未知方向停手；残仓不冒充退出成功 |

## 验证结果

`cargo test --locked --workspace`：81 项通过，含 2 项库内写盘故障测试、9 项 execution_safety 集成测试、回环 TLS/WebSocket 测试。`cargo fmt --all -- --check`、all-target clippy（deny warnings）、`git diff --check` 通过。无真实账户、凭据、交易所请求或资金使用。声明 MSRV 1.94，本轮使用 rustc 1.98，尚未在最低工具链复验。

## 阻止生产验收的剩余工作

1. 安全请求的真实签名传输、共享限频/应急额度、部分 socket 写和响应分类；持久 intent 与实际传输必须建立不可绕过的 ACK 门。
2. 真实倒计时请求/响应验证及超时后查询普通/条件单；倒计时不能充当持仓退出或条件单处理证据。
3. REST/private 重叠对账，包括模式、仓位、钱包、逐仓资金、成交/收入和未知命令；目前 recovery_required 仍不可自动解除。
4. 基于真实规则/资金/情景的所有执行前缀保证金与尾损审核；本轮实现共享预留合同，不声称完成完整压力预测器。
5. 独立看门狗进程的生命周期、主进程失联后的 fencing 接管，以及真实 reduceOnly 请求、拒绝/部分成交/断网后的处置。当前实现的是独立于策略的持久应急状态机，尚不是已验收的联网应急执行进程。
6. 在受控服务和获准环境中注入断网、长时间停机、限频、交易所错误、原始流乱序及账户活动；核验残余敞口，不能从合成测试外推“不可出错”。

协议核对来源：[Binance USDⓈ-M Trade REST API](https://developers.binance.com/en/docs/catalog/core-trading-derivatives-trading-usd-s-m-futures/api/rest-api/trade)。countdownCancelAll 需重复续期，0 表示停用倒计时；本地安全合同拒绝以 0/错误值 ACK 激活许可。该文档核对不等于本账户能力实测。

## 2026-11-08: Durable request accounting and authenticated wire gate

Installed runtime-owned request capabilities/costs, counter reconciliation, protected contingency, cooldown and completed identity retirement as WAL events. BudgetedSendAttempt binds command generation, safety clock, inferred request purpose and capability costs; reservation/attempt debit and send flag commit in one state/WAL transaction. Legacy send events cannot bypass an installed managed budget. Restart retains uncertain debits and clears budget readiness. Definitive command evidence resolves accounting without refunding consumed capacity.

WirePrepared persists exact normalized method/path/parameters after symbol/rule/unit/price/quantity checks. Same-generation replacement is rejected. transport::dispatch invokes the sender only after durable admission, then checks authority through its bounded write delay; failures keep UNKNOWN and debit. Signed REST adapter supports One-way LIMIT GTX, cancellation and limit amendment; credentials/signatures never enter serialized state. Hosts are restricted, redirects disabled, each request uses a fresh agent, mutations have no explicit retry loop, responses are bounded and HTTP success does not confirm an order. 429/418 preserve response evidence and latch cooldown; missing retry timing remains blocked conservatively. MARKET reduce-only is explicitly unsupported pending a separate validated market-order capability.

Five new regressions inspect recoverable WAL inside the mock socket callback, assert a single request debit, no second send, UNKNOWN retention/restart gating, atomic rejection, post-WAL permission expiry, definitive response accounting/retirement and cancellation wire binding. Strict clippy and workspace regression were run. No real signed HTTP was invoked; authenticated venue fixtures/account mode/recovery/watchdog/controller scheduling remain incomplete. No credentials were read and no order was sent. This increment does not mark the system complete; current gaps are in IMPLEMENTATION_STATUS.md.
