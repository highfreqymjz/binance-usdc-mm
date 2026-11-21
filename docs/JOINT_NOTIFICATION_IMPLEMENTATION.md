# 联合公共事件与私有通知：2026-11-16 源码语义快照（非当前完成状态）

**当前用途。** 关联同一订单的物理执行、生效与送达时钟，供 Fill/撤单延迟、右删失及库存退出估值使用。下文按原实现版本解读。[当前实施状态](IMPLEMENTATION_STATUS.md)

> **当前注意事项（截至 4c17feb 源码审查）**：联合公共/私有通知与已存在 `JointKernel` 必须仍是 QVI 生成元/残差认证的**唯一物理来源**，不能在 #110 新造独立 Fill/Mark/Delivery 模型。新增认证首达需区分真实 no-message Bayesian likelihood、事件时刻/交付、随机 QR baseline、连续 price factor、请求/风险以及同源财富。仅对候选函数 H 的有证 weak expectation，不自动保证未知真实 V 的全分布误差。见 [当前交付路线](IMPLEMENTATION_ROADMAP.md)。此文件后续历史实现日期不等于最新完成证据。


**本文余下记录冻结于 2026-11-16；不能当作最新 main 的实现状态或证明。** 最新能力/缺口见 [当前实施状态](IMPLEMENTATION_STATUS.md)，未来任务和 Owner 见 [路线图](IMPLEMENTATION_ROADMAP.md)。

记录于 2026-11-16。唯一规范为 [FINAL_SYSTEM_DESIGN.md](FINAL_SYSTEM_DESIGN.md)，实现状态与运行证据分别见 [IMPLEMENTATION_STATUS.md](IMPLEMENTATION_STATUS.md)、[MATHEMATICAL_ACCEPTANCE.md](MATHEMATICAL_ACCEPTANCE.md)。本文记录实现提交 `53f24463dedef6b3818e8eb177c54a4949211080`；源码存在不等于生产统计资格或真实账户授权。

## 1. 当时源码中实现的部分

Session 不再持有 Frozen/Held/JointPending 经济等待队列。真实观察通过 Session::joint_frame 形成 JointFrame，与原始 Frame 一同提交 Event::EvidenceApplied；Core 在同一事务中应用 canonical 事实和联合后验。公开事件收到后立即进入模型，不等待私有成交来决定此前事件是否 no-fill。

| 部位 | 当前职责 |
|---|---|
| session.rs::{joint_frame,apply_frame} | 翻译真实 source/epoch/sequence/receive/evidence 身份、公开 native trade range、真实 Fill 与减险指令终态；不产生模拟 Fill |
| input.rs::JointFrame | 携带当前 flow、观察、支持域和市场新鲜度合同，与 canonical frame 同提交 |
| engine.rs::State::apply_joint_evidence | 校验信息可用时刻、来源覆盖、去重、当前 flow、已知投影；原子更新联合后验与 likelihood |
| belief_qvi.rs::{JointLaw,JointPosterior,JointKernel} | 隐藏物理状态、延迟消息、可观察分组、控制与过滤使用同一 K |
| qvi_runtime.rs::Artifact | 同一模型的连续特征条件化、财富单位、已知投影、固定 T/g、已安装 V/Ŵ/Û 域检查 |
| Core State/WAL | 持久保存 posterior、pending、Hawkes/参数记忆、消费身份、模型/价值/风险身份；Session 不拥有第二份经济账本 |

模型条件化失败保留真实账务事实并锁定模型故障/不可用；不能撤销真实 Fill，也不能用重连、等待时间或空查询消除故障。后验错误或容量越界阻断相关新风险并继续现有保护职责。

## 2. 已实现的观察与后验类型

以下均为当前源码类型，不是拟议接口：

- ObservationIdentity { source, epoch, sequence, receive_ns, evidence_sha256 }：本地可用观察身份；交易所事件时间不替代本地 receive time。
- JointObservation::{Side,Public,Private,Other,Reconciliation,NoMessage}：公开、私有、其他观察、权威历史成交查询和有覆盖证明的无消息区间。
- Private { identity, legs, completions }：一条真实批次可同时包含成交和减险指令完成状态；不把同批次最后一笔 Fill 与 FILLED 当作两个独立到达。
- DeliveredFillLeg：稳定 OrderKey、native trade id、实际数量/价格、可选真实费用及舍入残差。未知费用不是零费用。
- JointPosterior：已知 mode/coordinates/order keys、时间、带质量的 JointBranch、已消费身份、已确认成交和已收到通知。查询确认与私有到达去重分开保存；completed_commands 保留已交付终态的稳定订单代次和标签，新 source sequence 的重发不重复计似然，后补费用仅补账务元数据。
- JointBranch：分支物理 mode/coordinates/order identities、pending 交付状态、该路径累计财富。隐含仓位不是 canonical 已确认仓位。
- PendingNotification：物理事件、phase、发生时刻、public range、已交付/丢失状态、部分成交腿和可选指令完成交付。PendingFillLeg 保留 delivered/lost/reconciled 数量及执行价格偏移。

重复身份在特征 likelihood 之前去重；同一 source/epoch/sequence 对应冲突内容直接拒绝。相同纳秒不推导跨流撮合全序。模型时间由必填固定 time_origin_ns 与绝对 receive_ns 的整数差投影，禁止直接把 epoch 纳秒转浮点秒。Delivered 另保留 received_ns；已知绝对 T 直接按整数截止。NoMessage 要求完整覆盖；未知间隔、断线和空历史页面不能解释为“期间没有成交”。

## 3. 同一物理 law 的过滤与控制

### 3.1 物理转移和消息转移

JointLaw 引用 Model 的物理事件、财富、reset 与订单槽位运输；不是额外建立一个独立 Fill intensity。物理成交先改变分支库存、订单余量和财富，并生成 pending 交付。公开/私有的到达顺序由 phase law 条件化：

~~~text
K_public(y; i,j) = sum_u K(y,u; i,j)
b_after ∝ b_before × P_M(delivery | pending physical path, local history)
~~~

因此 public-first 与 private-first 都不能用收到顺序伪装交易所物理顺序；后到通知不证明此前其他 public trade 没有成交。一个公开范围和多个自身部分成交通过稳定订单/成交身份关联；缺少原生范围或不在支持域内时拒绝，而非按“队列仅剩一个项”猜配对。

真实 Ledger 只按权威 Fill/费用身份记账。私有到达对已有物理分支条件化，不再次产生 Fill 财富、不再次激发同一物理市场事件，也不重复收费。历史查询使用独立 Reconciliation 观察；空页面和订单快照仍不证明没有未通知 Fill。

### 3.2 无消息、连续观察和 Mark 财富

无消息使用同一生成元推进隐藏物理事件、phase survival、每个 θ 的 Hawkes 记忆与连续状态。joint_silent_step 的正性步长和归一化检查是有限运算不变量，尚无完整连续过滤误差界，error=None 不得改成零。

实时连续观察与控制使用相同有限 cubature。只有本条来源实际更新的特征参与条件化；旧 snapshot 不覆盖所有分支，也不把市场观测与未收到的隐藏状态混淆。当前条件化支持有限原子，尚没有任意实数接收时刻/价格的连续密度与完整域证明。

JointMarkWealth 把实际 catalog 库存、官方 Mark 轴和 tick×lot 货币单位绑定。每个连续原子计入物理库存乘 Mark 增量；点跳跃已计入的增量不重复计，wealth_rate 表示独立资金现金流。编译与安装分别核对合同单位，单有相同 hash 不能替代数值单位检查。required price_atoms_per_tick 绑定精确实际 Tick；QuoteEdge 使用独立 Mark/BestBid/BestAsk 与订单限价锚点推导，市场 BBO 不随自身订单存在性改变。独立 BBO 与已知订单锚点已有联合通知定向检查；这不证明完整连续观测域。

### 3.3 减险 IOC 的已支持子域

Builder 的显式 joint.reduce law 可描述单个受支持减险 IOC 的部分/全部/拒绝 outcome、相对限价的实际更优成交价、Taker 财富及完成通知。最后成交消息可携带终态；没有同批终态的剩余完成通知另走 receipt hazard。终态先于尚未交付 Fill、并发多订单 IOC 及缺失 scope 的情况仍不受支持。声明参数和 provenance 不是经真实订单识别的资格。

## 4. 同一信息集的一次决策与固定终点

JointKernel 先合并相同可观察 emission，再选择一次动作；禁止每个不可见物理分支分别最大化。合法动作和风险按完整分支检查，不能先求平均库存再检查可达敞口。

ValueRepresentation::{Dense,Joint} 明确分开。Dense 仅为数学诊断；生产 ModelRelease::admit 要求 Joint。Joint continuation 离线编译同一不可变 M、绝对 T/g 下的 V/Ŵ/Û，在线仅查已安装的精确信息域。正常观察不逐笔重解整个 T，也不重新授予期限；未覆盖时刻/后验报 OutOfDomain，容量不足报 ComputeDeadline，不删除合法动作或正概率分支来完成计算。

T 后的 JointExitContract 是同 K 的固定可观察政策 g。dispose_until 是有限处置图的边界；tail:null 要求该边界真实模型状态已 resolved。启用 tail 时可接同 g 的有限闭合吸收续值，保留所有正概率 survival。当前 tail 仅接受平稳、单 hidden state、单分支、无 pending/确认成交债务、无 Time/scheduled/nonlinear law 且精确状态图闭合的子域；不覆盖一般通知/多分支/失联退出。详见数学验收 §9。

approved_exit_policy_identity 绑定实际 T/g、所选流/冲量/执行模板、物理/通知 law、catalog、财富单位、风险和货币合同；不把求解容量/容差当作资金政策身份。安装核对 RiskMandate.exit_policy；核对通过仍不是独立资金授权。

## 5. 恢复、模型迁移与严格 schema

State 持久保存活动或 retained 联合统计状态。Restart 撤销执行能力/旧候选并保留统计边界；补消费/重过滤必须遵循原始本地信息可用顺序。没有记录的停机不视为无消息；不能把晚到 query 重新标成早已收到的 stream 通知。

ReactivateContinuous 和 ReplaceObservedModel 已有显式验证入口。激活需要身份、绝对时间、原 T/g、风险资源、全部未决订单、known projection 与因果历史相容；不兼容即拒绝。新模型的 causal refilter 与原子替换不回滚账务、真实订单或已用资源。该能力不等于任意缺失历史/参数网格/β/旧 pending 都可可靠迁移。

当前 engine::STATE_VERSION=20、contracts::RELEASE_SCHEMA_VERSION=7；同版本 checkpoint fixture 以当前 State 编码后解码并核对摘要。旧 checkpoint、旧 dense/rolling release、旧持有队列合同和缺失 required nullable 字段不能手改版本号复用。joint/mark_wealth/exit/continuation/tail 中显式 null 表示对应能力缺失或不适用，不会选择旧兼容路径。

## 6. 未闭合的生产条件

1. 有限图验证不证明任意连续 t/X/b/r 可求值、动作边界可安全插值或过滤/积分误差有界。当前 joint_continuous_domain 缺口仍真实存在。
2. 真实 action-conditioned 联合未来 law、完整价格/数量/层级/库存支持、候选外差及统计置信合同未形成。ActionEvidenceSummary 只记录诊断证据；旧 hash/样本数/50–50 基准/历史损失伪资格已删除。
3. 同一路径的 peak/exposure/holding/首次 margin crossing、强平/ADL、失联和处置成本没有完整状态与界。Mark 财富正确不等于路径风险合格。
4. 有限常系数生成元已接入金额局部缺陷与 CTMC Poisson 尾残差界；一般多分支、pending、无限连续状态或不可吸收 g 不能凭它通过。
5. 最新目标 Linux 的全链路延迟、真实账户保护/恢复和经济收益没有取得。Shadow 无自身 Fill，不得填入虚构自身订单训练样本。

截至本记录，普通新增风险不能因本轮代码实现被宣布合格。完整验收必须另取得上述数学/统计/真实部署证据；禁止以删除 Unknown、改 bool 或放宽门实现“完成”。
