# 当前实施状态：2026-11-09

唯一目标设计是 [FINAL_SYSTEM_DESIGN.md](FINAL_SYSTEM_DESIGN.md)。验证证据在 [VALIDATION_LOG.md](VALIDATION_LOG.md)，连接层说明在 [EXCHANGE_CONNECTIONS.md](EXCHANGE_CONNECTIONS.md)。本文只列当前实现和缺口，不保留旧阶段、备用策略或模型晋级路线。历史状态已并入验证日志。

## 当前已实现

- 共享 mm-core / trading-types 和独立 exchange-connectors；原 binance-mm 可执行项目已由连接层任务迁出，保留的生命周期/协议回归位于 tests/legacy-regression，不能作为第二个交易入口。
- 事件驱动的局部联合观测强度、无消息后验/似然、联合标签后验；周期批次的联合分类 law、已知记忆衰减、批次似然和有限时间 Bellman 算子。两种交付机制属于同一个模型合同，不是策略竞争。
- 观测似然拟合与评分、共享 core-model 工具；解析测试核对混合生存概率、观测密度、Poisson MLE、周期分类 MLE、联合财富和两步 Bellman 值。
- 直接接受局部联合 law 的模型编译器，删除自动附加全市场队列/执行重建的入口。JointWealthAttachment 验证同一局部路径的库存、费用、官方 mark 与合约单位；MarkPrice 与 Reference 分开绑定。
- 运行时使用持久局部先验，移除旧 JointPosterior、InstallPolicy/ObservePolicy 和独立会话安装接口。参数更新绑定旧哈希、当前事实版本和重算后验；不改变会话终点或补回风险预算。
- 模型观测失败不会回滚同帧真实现金/成交/盘口事实或来源游标，而是锁住策略。重启回放保留事实，账户恢复锁独立保持。
- 有界联合搜索已改为以部分策略 Bellman 松弛为上界的分支限界；在64组小型风险约束问题中与穷举结果逐一对照。单节点改善与全策略穷举只编入单元测试。
- 当前合法整数动作域可绑定到已校准的命令/后验重置模板。精确FSM预览不匹配、无执行支持或同一命令存在竞争模板均明确处理，不自动补造队列分布。
- 已删除 BOCPD、隐藏 regime、run-length 和切换率，旧策略 CLI 分派与工作流示例已删除。旧结构数据迁入测试 fixture。
- 账本、WAL、UNKNOWN、请求预算、fencing、发送门及恢复/连接库保持共享。连接层的分页、重叠对账、deadman 与 Session 调度接口由另一个任务负责。

## 尚未完成的交付项

1. **真实规范化数据到模型 schema 的自动适配**：把实际接收的盘口、交易、私有订单/成交和 mark 绑定到联合标签、局部状态与特征，完成真实时间外校准和支持域检查。现有通用核和合成闭环不能代替这项。
2. **动态控制与计算合同的完整贯通**：合法动作域/校准模板绑定和原子模型更新已有接口；还需自动动作扩展、继续价值缓存/稀疏化、增量计算及主循环截止调度，避免依赖大网格重建。
3. **持续运行整合与故障验收**：把模型刷新、账户恢复、调度和发送接入同一长期服务，部署独立 watchdog，并运行断流、未知命令、恢复、WAL 和保护动作的整合矩阵。连接库能力不能直接签作整个服务完成。
4. **最终清理与发布验证**：稳定另一任务迁移后的入口/依赖，更新所有示例与文档；最终全测试、部署配置和真实账户条件。声明 MSRV 1.94，本机未安装 1.94（仅稳定 1.98），MSRV 仍未本地验证，留待 CI。真实账户条件（真实费用、延迟、净优势、容量、尾损）均标记为 `实测待验收`，需要真实账户授权才能验收，绝不以合成离线检查或测试通过替代实盘验收，不编造数字，不宣称盈利。

## 最近验证

2026-11-09：工作区测试194通过、0失败、1项既有忽略、1项本地TLS测试明确过滤。workspace all-target严格Clippy通过，workspace fmt通过。新增覆盖包括参数不随机切换、旧schema拒绝、示例hash一致性、构造取消、未搜索候选目标检查、联合动作陷阱、预算计数及重复风险证据。

不带过滤的全测试命令因自动审批用量限制未能执行；这不是本地TLS测试通过。声明MSRV 1.94，本机stable 1.98，MSRV仍未验证。活动Git index保留未完成合并记录；未暂存、提交或更改相邻main目录。没有发送真实订单。


## Connection service migration, 2026-11-09

The default application is now exchange-connectors. The binance-mm and joint-model binaries were removed; shared model jobs are in mm-core and exposed by the unified model subcommand. Historical fault/protocol fixtures are isolated under tests/legacy-regression and excluded from production dependencies. The clean duplicate main worktree was removed without deleting its branch history.

The continuous evidence service now provides bounded public/private workers, one raw-WAL/core writer, protocol-triggered reconnection, restart locking and graceful stop-file shutdown. An optional owner-only control socket feeds typed evidence/model inputs and an optional fenced driver executes the shared scheduler. Automatic history/counter bootstrap and separate watchdog takeover remain implementation gaps, not merely missing live tests.
