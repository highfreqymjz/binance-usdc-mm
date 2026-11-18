# 多 Agent 执行与文件所有权计划（当前合同）

> 2026-11-18 UTC 基线 `4c17feb`。**先看[最终设计](FINAL_SYSTEM_DESIGN.md)，再严格执行[完整路线图](CERTIFIED_QVI_IMPLEMENTATION_ROADMAP.md)**。本文件是当前协作和 PR 顺序的唯一工作安排；旧 PR #145 等冲突叙述均属历史，不再是当前主线待合并事项。任何任务以开工时实际 main 为准。总控 [#107](https://github.com/highfreqymjz/binance-usdc-mm/issues/107)。

## 一、不可变生产边界

- 两 Rust crates：`mm-core`、`exchange-connectors`；Shadow hard no-send 和单独授权 Real。单写者、精确 atoms/WAL-before-send、fencing/UNKNOWN、独立保护流程。
- 保留 QR-Marked Hawkes、Joint Bayesian、唯一 Joint Kernel、固定绝对 T/g、净财富 QVI；新增 Residual-Advantage 是**数值/认证层**而非新交易策略；无 RL、固定价量/TTL/比例、Paper/Replay、模拟 PnL、第三 crate 或 CI。
- 真实账户/地区/当前 Maker=0/官方请求额度、保护金额和损失/库存授权是硬准入。数学证书、公开统计或合并 PR 不获得资金许可。
- **Owner 唯一写入**，对有争议跨 owner 类型必须先由 #107 冻结字段、时间和单位；其他 Agent 不得同时动该文件。

## 二、12 条 Issue 的唯一 Lead Owner / 文件归属

| Owner Issue | 主责文件（相对 crates） | 必须交付 / 不可重做 |
|---|---|---|
| #107 Integrator | README、AGENTS、docs 权威文本、Issue；跨模块 API schema 由 #107 负责串行落地 | 冻结 K→Residual/Path/Request/API、合并与 DoD；不把 PR 完成等于生产资格 |
| #96 Joint Kernel | `mm-core/src/joint/{hawkes,belief_qvi,parametric,fitting,latency,queue_lift}.rs`；`exchange-connectors/src/{release_builder,release_calibration,training_export}.rs` | 保留 Hawkes 和共享真实 K；可观察信息生成元、weak first arrival、量参数化执行核和 Own Order 统计；**独占 release_builder.rs** |
| #110 QVI Solver | `mm-core/src/joint/{qvi,qvi_runtime,compile,controller,actions,mpc}.rs`；特别是 `qvi_runtime/window.rs` | §16 命题 C 的代码资格、BudgetLeaf 风险联动、残差上下界、Keep/Cancel、完整动作分组、低延迟 g 复用；不重做 #180/#184 |
| #56 Mathematics | `docs/MATHEMATICAL_ACCEPTANCE.md` 的独立证明/反例；可附 Mathematica 产物 | Proof A 自融资、B 同核生成元/Residual、C 全动作域、即时 g 可行及首次越界/无限尾假设，不能直接抢 qvi.rs |
| #58 Wealth/Risk | `mm-core/src/{risk,ledger,rules}.rs` 与 `mm-core/src/joint/wealth.rs` | 精确财富单位、概率路径风险仅在显式授权下、终端 g 失败/ADL、认证风险证书；不改 #96/#110 核 |
| #54 Execution | `mm-core/src/{journal,fencing,handoff,recovery}.rs`；`exchange-connectors/src/{driver,execution,watchdog,reconcile}.rs` | 请求命令/服务器时间接口、WAL、UNKNOWN、保护预算、发送前复审、死锁/撤单/核账 |
| #108 ExchangeFacts | `exchange-connectors/src/{binance_account,auto_recovery,instrument,fees,rest}.rs` 及规则元信息 | 官方账户/USDC 合约/费率/资产/时间不确定区间/限额/保证金档位的来源与有效期 |
| #55 Causal Input | `exchange-connectors/src/{session,market,private,stream}.rs`；共享 Canonical 类型交 #107 | 完整公共/私有因果收包、覆盖、重复、批次/同 Sweep 与无消息逻辑；不在 Connector 复制 Fill 模型 |
| #109 Reactor | `exchange-connectors/src/{daemon,main,service,status_server}.rs` | 单 Shadow/Real 入口、事件增量过滤、证书缓存失效/ComputeDeadline、保护优先与不积压 |
| #111 Evidence/Perf | `exchange-connectors/src/{runlog,learning_store,learning_report,stage_marks,evidence_report}.rs` | 真实自身订单证据、分离 events/decision/proposal/send/fill 计数、P99.9/RSS、归因错误 |
| #112 Linux/Deploy | `deploy/bin/*`、`deploy/systemd/*`、`deploy/README.md` | 最新不可变 Linux ELF/manifest、hard no-send Shadow 与独立 watchdog/恢复核验、仅授权 Real |
| #91 Cleanup | `Cargo.toml`、已证明废弃文件/依赖及必要 `engine.rs` 更改 | 在真实调用/编译证据后删除过时模拟，**不得重复 Arc<Artifact>、fingerprint cache 或任何风险核** |

交叉路径冲突：`joint/mpc.rs` 仅 #110 写，`joint/wealth.rs` 仅 #58 写；`qvi_runtime/window.rs` 仅 #110 写；`release_builder.rs` 仅 #96 写；`driver.rs` 仅 #54 写；`daemon.rs` 仅 #109 写；`session.rs` 仅 #55 写。需要变更别人的文件时提交 API/签名提案给 #107，不要直接覆盖同名文件。

## 三、严格实施批次

**Wave 0 — #107/#56 冻结合同（所有 owner 必须等接口冻结才写跨模块代码）**：
定义 `JointGeneratorOnPotential` 输出/单位、对候选 H 的 certified weak operator、`PathRiskCertificate` 的时间/策略作用域、`PolicyBoundCertificate` 的完整身份、请求服务器时间区间和 `L_{π_a},U_safe,scope_gap` 的严格语义。初步 owner 协商不改变经济目标和授权。

**Wave 1 — 四项 P0（允许各写各的文件）**：
#110 + #58 修 BudgetLeaf/WindowTail 未来风险；#56 + #110 + #58 检查 #189 即刻 g 的 t<T 合法性和同一策略风险；#54/#108/#110 将真实服务器时间区间接入 QVI/RequestBudget 并证明 request-axis 上下界方向；#110 记录/消除重复 g 求解。每项必须有源码级失败反例和完成证据，不能只改注释。

**Wave 2 — 数学原语（可并行）**：
#96 提供唯一同 K 生成元/首达 weak operator；#58 提供同一财富分解和路径风险；#56 独立验证鞅条件、事件期望、终端 g、随机跳跃/Guard、残差超解的可积性和 tail。不要新建第二模型或新 crate。候选价值 H 可以近似，**认证上下界必须严格**。

**Wave 3 — QVI 完整实现（依赖 Wave 2 API）**：
#110 保留 #180/#184，增加真正的 `L_{π_a}>U_safe` 经济比较、同 K Keep/Cancel advantage、合法价量/层数/DAG/δ 分组与有证 `U(G)`，对不覆盖范围 `scope_gap=Unknown`。当前 #182 候选保留为优先搜索，不当作全集。

**Wave 4 — 真实资格**：
#96/#111 Own Fill/Partial/删失/Markout/费用/退出的行动条件前瞻资格；#58 一般连续首次越界/ADL/失败 g；#54/#55/#108 成交时序、真实执行许可、全部订单/请求保护。`risk_actions_qualified()` 只有在真正模型内/统计/账户证书获得后按支持域修订，不能简单更改一个 bool。

**Wave 5 — 最新 Linux 真实 Shadow**：
#191 已定位真实后验分支超过 maximum_branches=64（pending 物理事件 × 扩散 atoms）；Owner #96/#109/#110 须先解决可证表示/截断尾与执行预算，不得直接增上限或丢掉未知事件后报成功。
#109/#111/#112 在冻结最新源码、Release/参数/数据身份下构建并运行完整 no-send Shadow；记录 Receive→Proposal P99.9、Peak RSS、CPU、backlog、计算截止、Hawkes/belief 更新和每阶段次数，区分 300Hz 内部求值与受限真实 orders/s。之前 2vCPU/1.9GB 曾爆出 >20万状态且 verify 与 Shadow 并发 OOM；旧基准不算新完成记录。能跑出真实数值后才进一步优化内存或缓存。

**Wave 6 — 独立授权 Real**：
仅 #107 最终裁定 §16 各领域成立、账户在合法许可范围、用户明确授权实际产品/资金/最大损失/T/g/保护及学习订单，#54/#108/#112 才能验证 Real 全链路。没有许可则状态是 **NotVerified**，不是自动发单。

## 四、每条 PR 必须提供的字段（合并前）

- Base `main SHA`、唯一 Owner、修改文件、跨模块 ABI/schema/文档兼容、能否使现有 Proposal 失效；一个文件不可同时被两个 Agent 改。
- 当前 K/ModelRelease/TimeOrigin/Posterior/T/g/RiskMandate/账户/请求来源身份和数学单位。
- 对应 [路线图](CERTIFIED_QVI_IMPLEMENTATION_ROADMAP.md) 的子项、证明的定理/反例、被覆盖合法域、数值/统计证据、剩余 `Unknown`。
- 实际执行过的 Rust 检查/数学证明/真实硬 Shadow/真实账户安全观察；没执行的写 `NotVerified`。不启动 CI/模拟撮合/回放利润。
- 性能变动明确热路径新的 `solve_sparse` 次数、分配、状态数、RSS 和目标机实验，而不是“SIMD=一定快”。
- 与 §16 相对应的保守回退：截断/无样本/域外/时间过期/失败 => 不增加风险；不能停止合法安全撤险。

## 五、合并与更新规则

#107 串行核对 HEAD、文件 Owner 和 Schema，再合并所有已完成小 PR；不用过期 PR 描述推断当前代码。最后只对实际拿到的证据填写 [实施状态](IMPLEMENTATION_STATUS.md)，将 Issue 的已实现子项和未关闭 DoD 分开；不因代码合并、文档更新或 Shadow 能连接市场关闭 #107/#110/#96 等整体 Issue。用户未要求 CI，不得新建或运行 CI。历史状态与实验原始数据须保存且按原 SHA 引用，不能改写为最新 PASS。
