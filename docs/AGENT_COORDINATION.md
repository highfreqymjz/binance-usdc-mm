# 实施协调与交接

唯一目标规范：[FINAL_SYSTEM_DESIGN.md](FINAL_SYSTEM_DESIGN.md)。当前能力：[IMPLEMENTATION_STATUS.md](IMPLEMENTATION_STATUS.md)。执行流程：[COLLABORATION.md](COLLABORATION.md)。本页只维护归属、依赖和待办，不复制模型或运行规范。

## 当前基准与范围

2026-11-10完整修复轮，输入基准`bf4aac4`，共享集成目录当前分支`agent/55-bridge-integration`。远端架构基线为`coord/architecture-baseline-20261110`、draft PR #59；未合入main的能力不可宣称main已具备。开始工作必须重新核实Git状态、远端SHA和GitHub认领，禁止切换其他人的共享目录。

用户授权统筹实施必要集成修复并安排subagent完成系统。模型框架冻结，生产只保留做市与必要保护；真实账户/资金实验仍需独立明确授权。

## 本轮文件归属

| 任务 | owner / 工作树 | 独占范围 | 交付状态 |
|---|---|---|---|
| A/B #52/#53 | complete_adapters，`/tmp/hf-adapter`，`agent/53-adapter-consolidation` | adapter、adapters、registry、capability、execution、rest、reconcile、auth、lib必要导出、新适配测试 | 实现中 |
| C #54 | complete_runtime，`/tmp/hf-runtime`，`agent/54-runtime-completion` | daemon、driver、service、auto_recovery、bootstrap、stream、broker、control、watchdog、新runtime测试 | 实现中 |
| D/F #55/#57 | complete_model，`/tmp/hf-model`，`agent/55-model-wiring` | session、observation_bridge、market、mm-core engine/input/joint、离线发布入口main、新模型测试；connectors.rs仅d55段 | 实现中 |
| E/G #56/#58 | 统筹集成，非作者交叉审核 | journal、公共测试适配、Cargo/CI、示例、文档、CLI smoke、完整工程验收 | 实现中 |

service由C独占；lib由A/B独占；main由D/F独占；journal由统筹独占。engine由D/F独占，C请求时钟/资源接口；connectors.rs的d55段由D/F迁移，其他段统筹适配。任何共享文件变更须先明确区段和提交顺序。

旧局部修复已集成：缓存/证书8b8658b及测试bf4aac4；Session事实事务12fc382；恢复水位ce9ef82。它们是局部证据，不等于当前完整任务通过。临时worktree待集成提交保留后清理，不形成并行产品。

## 必须关闭的交接

1. **同一适配路径**：删除伪连接、伪订阅和裸send；注册表调用真实stream/规范化/prepare/query合同；协议、签名、金额、回执只有一个实现。第三synthetic adapter使用同一入口输出标准事实，不更改经济核心。
2. **同一事实/模型链**：canonical簿为唯一盘口；独立mark/reference；版本化完整批次和私有观测；事实提交后增量后验、有限候选、持久风控准入自动执行，包含无消息推进。固定模型由离线发布包加载，不能用手工control或假Delivered完成接线。
3. **有界生产运行**：公平调度；所有慢网络由有界worker完成；单写者保留账务/预算/WAL/fencing；receive/apply/admit/send分离；旧epoch结果、超时和UNKNOWN按证据处理。
4. **完整恢复和停机**：必需私有流集合及重叠验证、活动单与历史完整性；停止新增后受控撤单/减仓/核对；超时保留unclean和残余风险；watchdog仅减险。日志总量及历史恢复内存有界。
5. **离线交付与独立验收**：构建/验证发布包；两所配置及第三adapter；满队列、慢I/O、丢结果、重启、旧owner、WAL/磁盘故障；费用/容量分析按需离线。无真实证据不得声明账户可用或经济有效。

具体计算逐项按设计16.3，阶段门按16.4，缺陷反例按16.7，故障按EXECUTION_SAFETY_ACCEPTANCE；本页不另定义一套门槛。

## 认领与完成模板

GitHub [#51](https://github.com/highfreqymjz/binance-usdc-mm/issues/51)总控，#52–#58为唯一任务入口，不再另建重复TODO文档。

- 开始：评论认领agent、任务、base SHA、分支、绝对worktree、精确文件、上游接口和验收命令；无评论不视为已接单。
- 实施：先复现缺陷；输入输出明确单位、时钟、唯一写者、错误/未知语义和资源界。不得复制旧核心或以mock成功冒充生产接线。
- 交付：提交代码/接口→设计条款→独立反例→实际命令结果的映射，列未知、忽略项、未取得真实证据和下游条件。
- 验收：fmt、all-target clippy、workspace tests、MSRV、rustdoc、release/CLI smoke；依赖改变另做audit；关键改动必须非作者审核。
- 状态：未开始、认领中、实现中、待审核、已合并、实测待验收、验收通过。编译、单测、合并、真实可用、经济有效分别报告。

用户新要求先整合最终设计再更新任务；历史审查/日志不是新的实施指令。发生模型框架冲突或缺少必需真实输入时报告具体依赖，继续独立可完成部分，不能填零或静默删除需求。
