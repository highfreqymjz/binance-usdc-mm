# 实施状态：2026-11-08

按唯一 v2.0 规范实施，整个项目尚未完成。旧 Kraken crate、入口、配置、数据和构建产物已从活动项目移出；通用精确十进制解析已迁入 binance-protocol，不依赖旧 engine-core。

| 阶段 | 实际状态 |
|---|---|
| B0 | 部分：depth、普通私有执行事件解码、精确单位、LIMIT 基础过滤器、REST HMAC、HTTP 分类；exchangeInfo 编译器已实现基础 LIMIT 过滤器并保留其他过滤器；完整 capabilities、其余过滤器与全部私有事件待实现 |
| B1 | 部分：L2 快照/增量序列、失效锁存、原子更新和离线 replay CLI；已加入公共 TLS/WebSocket 采集、有界日志线程、原始行情日志与封口校验回放；已加入有限快照 coverage 和独立 tradable 判定；模型参考流消费待实现 |
| B2–B3 | 已有经济等价账本、迟到费用合并、hash-chain WAL、持久 intent/send-attempt、离线恢复、规则版本检查、敞口预留，以及 ES/维护保证金算子。已有原始私有帧持久回放、订单身份绑定、乱序逐笔/累计缺口合并、账户部分更新及恢复锁存。尚无真实私有连接、REST 钱包/逐仓闭环对账、完整风险审核、生产恢复和网络执行。 |
| B4 | main 已有 joint 离线检查点：QR-Hawkes、共同核稳定性证书、数量标记尾部、共享 FIFO/撤单分配、潜在路径观测桥、隐状态、删失延迟、稀疏 CTMC、拟合及制品。真实流适配、条件撤单标记归一化、完整校准、误差和可识别性验收、生产接入仍未完成；见 GitHub #6、#7 |
| B5 | main 已有联合 rollout、有限 Bellman/续值插值、整数全域 anytime 搜索、动作 DAG、留出评估和 Proposal。自适应时域、计算截止控制、完整前缀可达集合和独立账户安全核接入仍未完成；见 #7、#8 |
| B6 | 未进行账户连接或实盘；没有真实盈利与容量证据 |

模型检查点合入后有 58 项测试；本轮增加 CTMC 收益截断误差回归。实际运行结果见 VALIDATION_LOG。不能将参考算子或合成测试称为已经完成的生产联合模型。

CLI 已有 replay、scenario、recover、capture 和 replay-capture。scenario 仅处理离线合成事件；SendAttempt 只记录状态，不发送网络请求。recover 只重建状态，不授权恢复交易。

新增风险算子尚未组成完整保证金/尾损/健康/限频联合安全内核，不能用通过敞口检查替代通过全部安全要求。队列和变点是条件参考算子，不是已经校准完成的主联合模型。

资金账本新增显式 money scale 构造器，支持 18 位十进制资金单位；费用无法精确解析时保留原文并记录成交，迟到费用只扣一次。生产账户对接仍待完成，旧离线场景继续使用显式合成单位。

2026-11-07 私有处理增量：`replay-private` 按声明的资金精度处理原始 NDJSON；未知事件或解析冲突持久化为恢复问题。累计缺口在逐笔补齐后解除，孤儿订单、账户差异与关键事件故障仍保持锁存，不用计时器清除。取消发送不因缺手续费或规则版本更新而被新风险检查拦截。此入口仍是离线工具；尚未实现经 REST 证据核验后解除恢复锁的完整流程。

L2 的 `ready` 仅表示序列桥接；`tradable()` 还要求两侧最优价位在已知覆盖范围内。不能将外层零星更新扩展为连续覆盖。盘口增量先校验所有变更及潜在交叉，再提交受影响价位，不再复制整本盘口。

2026-11-08 协作检查：远端 main 为 6df3562，包含 PR #1/#2；#3（CI/依赖安全）和 #4（运行时性能）仍待审，claude/quirky-gates-k1vxpb 的参考流、Markout、轮换与日志批处理改动尚未合入。协作总控 #5，具体任务 #6–#9；是否认领以 issue 评论为准。完整流程见 COLLABORATION.md。

2026-11-08 模型合同增量：joint 目录已有 Hawkes、潜在路径过滤、共享队列、CTMC、延迟、训练、制品、续值和 MPC 实现，但上述旧表尚不能作为这些代码的逐条验收结果。本次补强观测去重、参数有限性和制品支持域校验，60 项离线测试通过，网络测试受沙箱监听权限限制。B4/B5 保持实现中；完整规范覆盖与生产接入尚未验收。

2026-11-08 条件撤单实现增量（codex/conditional-cancellation-marks，依赖 #10）：联合预测、潜在路径训练和状态相关 CTMC 编译已使用同一物理支持条件 law；不再截断超量撤单或把空价位撤单当自循环。训练支持上下文缺失时拒绝计算，CTMC 数量域外质量保留为 unsupported。此项对应 #7 的一个缺陷；真实流适配、账户执行恢复、截止控制、校准和经济验收仍未完成，B4/B5 不标记完成。

2026-11-08 系统恢复增量：已实现独占锁下原 WAL 校验续写、持久重启边界和离线 resume CLI。重启保留 UNKNOWN、阻止新增风险并允许取消；残缺日志失败关闭。尚无真实账户恢复证据解除锁存、私有连接和生产执行闭环，整个系统仍未完成。

2026-11-08 命令代际增量（实现，待独立审核）：每张订单的每轮 Prepare/Cancel/Amend 分配持久递增代际；CommandResult 必须关联当前代际、已有发送尝试和非空证据来源。拒绝旧代际、冲突重复和缺失逐笔成交的确认；拒绝撤单不释放剩余风险，拒绝改单恢复旧数量且不回滚成交。非终态 ObserveOrder 保留管理命令的 pending/UNKNOWN，不将查询时的 Live 状态当作命令失败。该结果接口尚待真实传输/协议适配器接入，证据字符串只是来源记录，不是自动验证 REST 证据的实现；恢复锁仍须后续完整账户对账才能解除。

2026-11-08 执行安全优先增量：新增 safety.rs，接通 WAL 的健康许可、deadman 请求/确认代际、共享损失/试验/保证金预留，以及策略之外的应急动作/减仓 intent。安全模式发送强制带单调时间；私有/账户/资金变化使旧许可失效；UNKNOWN 禁止释放预算或重复减仓。新增 11 项故障测试，完整 workspace 81 项通过。详细覆盖与生产阻塞见 EXECUTION_SAFETY_ACCEPTANCE.md。尚无真实倒计时/减仓传输、独立看门狗进程、完整前缀风险审核或 REST 账户恢复闭环；B2–B3 保持实现中，不以本地故障测试替代实盘能力。

2026-11-08 用户工程底座方案审查与实施：修订见 FOUNDATION_REVIEW_AND_PLAN.md，并同步唯一总设计。新增公共协议精确字段类型与独立 PublicFacts，接入 capture schema 2 的原始—标准化—快照提交—事实封口校验；旧 schema 1 保留原 depth 验证范围。Book 新增 generation、显式 knowledge、受连续 coverage 限制的 observed sweep 和资源失败关闭。新增流式日志读取、采集 serialized-byte 预算、异常退出 worker join，以及本地 Zstd 双哈希归档及 manifest 校验 CLI。新增 8 项合同/集成测试，完整 workspace 89 项通过。尚未完成云端归档、无缝分段、实际账户与生产执行闭环，不称为整个修订方案完整落地。

2026-11-08 handoff/request-budget increment: Fable-available child issues #13 private/REST recovery, #14 transport/deadman/emergency, #15 continuous archive/operations and #16 independent acceptance were published under #5/#8; no acceptance or GitHub identity is assumed. Codex #17 adds request_budget.rs and isolated tests. It implements versioned shared windows, uncertain accounting-time coverage, atomic admission, protected contingency, serial-correlated attempts, UNKNOWN debit retention, conservative counter merging, restart gating and safe identity retirement. It is an independent component, not a live transport integration; #14 must bind its state atomically to command WAL before socket writes. See REMAINING_WORK.md and tasks/shared-request-budget.md. Foundation PR #12 and other pending PRs are not merged-main capabilities.

2026-11-08 reviewed integration candidate: PR #3/#4/#10/#11/#12/#18 combined with semantic conflict fixes, four new integration regressions, 112 passing ordinary tests and separate release complexity validation. Status is an integration candidate until its PR and CI confirm merge; see INTEGRATION_REVIEW_20261108.md. Conditioned cancellation law is present in this candidate; live execution and recovery/cloud gaps remain. Active WIP model branches are excluded.
