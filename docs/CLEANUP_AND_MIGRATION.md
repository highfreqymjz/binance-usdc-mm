# 最终删除与保留清单

本表是最终代码与部署交付边界。目录以 crates/mm-core/src 为根。删除项指向具体行为和调用者；版本现状单独记录。

## 源码归属

| 文件 | 最终修改 |
|---|---|
| joint/generated.rs | 删除预生成执行组合；保留真实校准参数与模型构建 |
| joint/parametric.rs | 动态参数化订单与命令；取消完整 Catalog 依赖 |
| joint/belief_qvi.rs | 外部市场和自身执行分离；统一局部传播 |
| joint/belief_qvi/posterior.rs | 利用已有条件结构，避免反复展开完整分支 |
| joint/belief_qvi/evolution.rs | 简化连续状态，解析 Hawkes 和局部时间传播 |
| joint/belief_qvi/cme_fsp.rs | 只保留最终模型真正需要的有限投影算法 |
| joint/belief_qvi/birth_clock.rs | 移出热路径，仅在后台确有多事件传播需求时保留并验证 |
| joint/belief_qvi/outcome.rs | 所有预测共享同一个执行与首达算子 |
| joint/wealth.rs | 保留自融资账务，支持终点权益效用 |
| joint/qvi.rs | 替换全量递归求解为局部续策和 Anytime 改进 |
| joint/qvi_runtime.rs | 改为 Utility QVI 策略生成及发布 |
| joint/qvi_runtime/window.rs | 删除固定全局复核菜单依赖及线性财富续值相加 |
| joint/action_domain.rs | 保留合法动作语义，重构稀疏多档搜索 |
| actions.rs | 实时价格、数量与资金可行域 |
| risk.rs | 区分用户授权、动态资源和内生经济风险 |
| engine.rs | 移除单写者同步 QVI 与现场完整状态目录编译 |

## 删除的生产能力

| 删除内容 | 原因 |
|---|---|
| physical_drafts 的全组合生成 | 不需要预先枚举所有执行路径 |
| 所有价格距离组合的预物化 | 当前盘口和参数化转移即可确定 |
| 固定订单尺寸候选表作为数学域 | 应实时由资金及规则计算 |
| 固定订单档数作为策略 | 应由边际效用决定 |
| 固定持仓时间作为必填经营条件 | 应由库存价值与风险决定 |
| 固定全局 TTL 策略 | 改为订单独立复核 |
| 为每个动作重新传播外部市场 | 采用小型价格接受者共享预测 |
| 不必要的多维连续扩散 | 改为局部、可验证的市场预测 |
| 无误差依据的 Sigma 点压缩 | 不能正确代表所有尾部风险 |
| 完整执行 Catalog 的反复扩展与重编译 | 改为直接参数化物理转移 |
| 完整后验 Hash 作为唯一续值复用条件 | 应支持局部策略适用域 |
| 旧线性期望财富控制器 | 用净值归一化指数效用替换 |
| 通用全维风险资源网格 | 由真实资源及必要风险预测代替 |
| 单写者同步 QVI | 会阻塞行情与执行 |
| 强制依赖 reduce-only IOC 的终点合同 | 终点允许在授权内比较主动与被动处置，禁止无条件 IOC |
| 全 Hessian、逐对交互矩阵、逐单连续最优停止积分、固定 200 ms 心跳与每边 1–2 档上限 | 稀疏边际搜索、少量配对、事件及自适应时钟复核 |
| 固定 reduce_cross_ticks、ReduceGeneration 全组合预生成 | 复用 reduce_from_book、TemplateAction::Reduce 与 GeneratedExit，按实时成本产生合法数量和限价 |
| 全域 T−t 网格、强制在 Funding 前终止、默认低权益切线延拓 | 局部续值、真实授权期限、显式资金费及效用合同 |
| SparseBuilder 完整递归图、solve_compiling_frontier 单写者调用、review_plans 固定菜单和 continuation_cut 线性续值 | 后台局部传播与稀疏改进，保留 ConditionalGroup 及必要的数值原语 |
| 重复模型发布、预测及传播包装 | 统一为一个生产路径 |

## 混合模块的拆除边界

| 模块 | 最终处理方向 |
|---|---|
| joint/compile.rs | 减少完整状态工件编译依赖 |
| joint/controller.rs | 合并重复策略控制逻辑 |
| joint/shared.rs | 保留真正有用的共享与身份缓存 |
| joint/queue_lift.rs | 与参数化队列执行统一 |
| qvi_runtime/continuation_bound.rs | 只保留新局部效用续值需要的部分 |
| qvi_runtime/disposal_bound.rs | 按实际盘口、费用、延迟和失败分布计算主动与被动处置的价值界，去除到期必成假设 |
| qvi/cell_enclosure | 保留实际数值误差与风险必要原语 |
| cme_fsp/coupled_clock | 只保留新模型仍使用的时钟语义 |
| cme_fsp/slot_moment | 只保留条件执行核仍消费且有误差界的矩，删除与条件解析传播重复或无生产消费者的实现 |

## 完整移除回放

| 删除对象 | 最终承接方式 |
|---|---|
| replay-decision、wal-first-fault、以历史决策复算为目的的 wal-verify 功能、WAL 114915 专用验收和运行指标 | 在线记录当时的策略身份、输入水位、拒绝原因及耗时；独立保留日志完整性检查 |
| 历史行情注入、策略回测、虚拟撮合、合成 Fill/PnL、逐事件决策重建 | 小规模解析恒等式、进程故障边界检查、目标机实时 Shadow |
| training_export 中重建交易引擎及临时 replay.wal，启动、校准、模型激活或重启时扫描并重新应用历史事件 | 原子持久状态、增量统计与已成熟自身标签；有缺口时通过当前交易所事实核账或重新在线预热 |
| 依赖回放的 CLI 子命令、测试 fixture、基准、报告、诊断冻结工具及安装器/preflight 中的强制离线工件依赖 | 按在线生产消费者保留真实查询、状态完整性校验、版本检查和故障诊断 |
| 自身冲击博弈、跨市场交易控制、Taker 增仓、反向开仓或无条件 IOC 到期回退 | 小型价格接受者域和 reduce-only 处置授权 |
| 以固定后验分支、256 个状态、8000 条转移等预编译容量作为模型支持条件 | 共享资源预算、可量化逃逸质量和效用尾界；保留交易所及实际通信容量 |

对应删除范围包括配置键、生成器、feature、序列化版本、调用者、安装脚本、CLI 帮助、告警和验收用例。撤销旧经营限制需要授权迁移。固定手数、档数、持仓时长与 TTL 不作为经营必填参数。

## 保留的真实义务

盘口同步、缺口检测、私有回报、订单 FSM、整数账务、成交去重、在途命令、请求限额、真实账户风险、WAL 发送前持久化、单写者 fencing、watchdog、崩溃恢复与核账。历史审计记录和未结义务保留；禁止把删除回放解释为删除命令持久性。
