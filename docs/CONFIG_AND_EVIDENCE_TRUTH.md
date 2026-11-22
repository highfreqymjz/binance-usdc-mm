# 配置真实性、公开实验与真实 Shadow 的单一验收账

> 核查基线：`19470f68a6eb`（2026-11-22）；配置入口修复另见本次 PR。本页是**当前事实与验收阻断**，不构成资金授权、构建成功或利润保证。历史 `docs/evidence/` 保持原始记录。代码变更若尚未在目标主机执行，仍为 **NotVerified**。

## 0. 三类证据严格分离

| 类别 | 当前可证事实 | 明确不能推出 |
|---|---|---|
| 历史公共成交流 | 2024-01-15 BTCUSDC aggTrades，43,400 行；中午切分，后 12 小时（43,200,000 ms）冻结公共 Hawkes 占用概率 NLL = **137297.0740178043**；同桶 Poisson = **155441.1501084276**。[原始输出](evidence/2026-11-22-public-hawkes-recovery.json) | 不是 2026 实时数据，不是已安装 Joint ModelRelease、订单队列预测或经济 Alpha；固定 β/激励候选来自历史训练选择 |
| 公共在线过滤器恢复 | 同一个历史到达序列在中途把 `OnlineFilter` 序列化/反序列化，回放到末端，状态指纹一致；checkpoint_ms=1705320000000 | 不验证进程崩溃、跨平台差异、断流、持久 Core WAL 游标、联合 Bayesian 后验、在线 Trader 的 QVI |
| 带仓 continuation | 代码已经有已验证条件下的固定处置区间、可复用后缀缓存和严格状态绑定；一般带仓和在途状态的计算仍需支持域检查 | 缓存命中不等于完整联合模型证明、动态策略全域最优或目标机 P99.9；没有已识别 Reduce 时不等于真实可退出 |

相同历史数值的重新得到，是**固定目标的回归核验**，不是统计独立验证。报告必须标记数据日、模型 SHA、训练切分、观察桶语义、误差量纲、运行二进制 SHA。公共聚合成交评分不代替 `joint/hawkes` 下可观测联合发布的似然。

## 1. 不能再让演示资金/处置输入成为正式模型

仓库示例 `examples/binance-shadow.json` 的 `core.mandate` 是 **PLACEHOLDER**：`capital_product_atoms=10000000`、`maximum_loss_product_atoms=100000`、`max_absolute_quantity_atoms=100000`。示例资金精度四位，数量精度三位（lot=1），分别相当于 **1000 USDC、10 USDC、100 BTC = 100000 lots**。这不表示用户授权的实际规模或经风险验证的退出能力。

`mm-mkconfig.py` 的 `--lifecycle` 必须拒绝 PLACEHOLDER、跨交易对套用和不一致的资金/数量单位；不能通过把 `maximum_inventory_lots`、`maximum_nodes`、`maximum_states` 改成小值来伪造生产模型的全域覆盖。用户应先给出真实希望研究的资本、最大亏损、最大绝对敞口，确认实盘时另需独立账户授权和动态市场规则。

若配置了 model_lifecycle，则 Core 和 lifecycle 的 `expires_ns` 必须为同一个有限绝对 T。**纯公开 no-send Shadow** 可以在 Core 设置仅用于估值的 T，但 `private=false`、`execution=null`、`control_socket=null`、所有 transport capabilities=false，`quote_sides/max_gross_quantity_atoms/max_holding_ns/max_exposure_atom_ns/exit_policy=null`；这不是 Real 许可。未启用 lifecycle 的纯采集模板继续保持 T=null。

`examples/model-lifecycle.json` 的 `joint.generated_exit` 提供**选择规则**（待完成确认→撤单→Reduce→完全结算），但 `joint.reduce=null` 并未声明具有数据来源的 reduceOnly IOC 成交/拒绝/延迟律。若图存在带仓模式，`release_builder::exit_action` 会因缺少已识别 Reduce 拒绝。**完整生命周期入口现在应提前拒绝该结构，而不能在长时间预热后构建失败，更不允许填假 IOC 概率、伪造证据哈希或把 tail:null 当已平仓。** 纯市场学习/公共统计可以继续独立运行；它不自动提供可执行的完整 QVI 出场链。

## 2. 一个完整的启动验收顺序

1. **冻结配置真值**：保存官方 instrument 规则、Core 资金/数量单位、明确的账户或公共实例身份、经操作者确认的资本/亏损/持仓、真实费用来源或标明 Shadow 费率假设、绝对 T 和 Funding。逐字段检查 SeedRequest/Generator/Binding/mandate，没有缩小或跨合约投影。
2. **静态服务校验**：与目标 OS/相同二进制运行完整配置的 parse + `ConfigFile::validate()`，确认 Core T=lifecycle T、独立 Learner 目录权限、schema、WAL 路径和硬无发送限制。构建无权限不等于模型可以构建。
3. **处置模型资格**：有可达库存就需要在同一支持域声明真实的 Cancel/Reduce 后继、部分成交、失败、延迟、费用、Funding 与终点现金；没有已识别真实路径则显示 Unknown，拒绝新增 Maker。固定 `g` 和严格 `tail` 不得改成简单 mark-to-market 假设。
4. **正式尺寸容量**：在本机已提交的 Core WAL 切点实测 Seed/catalog/模式数、最大支持状态、编译图/Release 字节、峰值 RSS、CPU、出错类别。触限是 Capacity/Unsupported，不允许暗中把授权库存从 100000 缩成 1。
5. **完整 hard no-send Shadow**：固定 SHA，独立实例和 WAL；达到 Warming→ModelReady→ObservedPrior→Active，出现真实联合后验和 QVI 候选/明确拒绝，记录延迟 P50/P95/P99.9、WAL 积压、RSS、异常和 Send=0。然后做同版完整 WAL replay 与断线/重启、Learner kill/OOM 验证。
6. **真实经济资格另外授权**：只有合法限风险真实自身订单才提供自己实际的 Queue/ACK/Cancel/Fill/Markout/Exit 标签。公共历史 NLL、缓存命中、诊断 Release、模拟成交和短时 Shadow 均不能开启 Real Maker 资格或证明净盈利。

## 3. Agent 和文档改动红线

- 一条结论只允许标注为 `SourceResult`、`CodePresent`、`LocalExecuted`、`TargetLinuxVerified`、`RealAccountVerified` 之一；**不能从前一项自动推断后一项**。
- `README`、`AGENTS`、`FINAL_SYSTEM_DESIGN`、`IMPLEMENTATION_ROADMAP`、`IMPLEMENTATION_STATUS`、`OPERATIONS` 和 `deploy/README` 都以本页的未验收边界为准；历史 Snapshot 不得当当前事实。废弃的 Maker Fee==0、独立常驻 Learner 还没有代码、跨事件 continuation 全无等断言需要删除或明确限定历史版本。
- 任何需要真实账户或实际资金才能确定的数据不得用例子代替；缺口应报真正阻断的字段/证据，不要以推迟验收、悄悄改容量或添加一套简化 QVI/虚拟执行来绕过。
- 本次文档/配置差异**没有**在东京主机执行；其正确性仍必须按第 2 节验收。新运行记录必须有实际 SHA、配置 hash、原始 WAL 身份与真实进程资源数据。
