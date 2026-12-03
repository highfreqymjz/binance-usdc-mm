# AGENTS — 研发执行入口

## 权威、目标与禁止事项

先读 [唯一最终实现蓝图](docs/FINAL_SYSTEM_DESIGN.md) §0 和任务相关 K0–K9，再读 [当前实施计划/状态](docs/IMPLEMENTATION_STATUS.md) 顶部与对应 Issue。最终蓝图是唯一生产数学/行为规范；Issue #406–411 是任务边界和验收，#485 是协调与现场证据；[数学验收](docs/FINAL_SYSTEM_DESIGN.md#17-唯一数学与生产验收) 是核对方法。研究、历史、评论、现有错误代码不构成替代合同。不要读取所有历史来猜目标。README 只索引唯一规范、当前状态和操作手册；不建立任何并行数学或研究文档。

目标：单交易对、真实净经济收益、健康合法且有正机会时连续提供 Maker 流动性、每侧一单；两个 Rust crates，Trader 唯一权威 Core/写者/发送者，独立 Watchdog。真实账务/订单/在途责任及已批准授权不可变；无新授权不部署、不发送、不扩权、不删除现行保护。禁止另建 Learner/Shadow、回测、虚拟成交、RL/离线策略训练、强制探索、全域区间 QVI、新 CI、额外 Agent 编排服务或重复生产优化器。数值核对、现有构建及定向验证不是回测。遵守最终蓝图的参数来源、内存/CPU/截止时间与持久化要求。前台当前条件响应+共享价量曲面+Keep/Refill，不等待后台库存全表；公共市场学习主体、私有仅执行校准。禁止逐 Q 重跑经济核、先全域几何排序、冻结参考直接发单、另设成交量奖励。P99≤5ms 为验收 SLO，不是交易门。

## 任务执行（Claude 负责人；Codex 实现；独立 Agent 审查）

1. 先同步远端，核对 base SHA、分支、当前工作和依赖。Claude/belugaming 为唯一集成协调者，维护者批准改变经济目标、数学语义、授权和拓扑。发现新数学问题先提交反例/影响/最小修复到现有 Issue；不自行建立新总体方案，不把研究当现行合同。
2. 按最终设计 §15 的 M0–M5 依赖接任务，未满足依赖不得用旧代理假接管。每个任务一个负责人、一个明确完成条件和可独立验收范围；不同文件/接口已冻结的工作可用独立 git worktree/分支并行，同一核心调用链只允许一个实现写入者；独立数学/源码审查可并行。不要共享可写工作目录或覆盖他人 diff。
3. 在现有 Issue/状态页记录本轮计划：基线、目标 K、读写文件、输入输出、实际消费者、验收、旧入口退役。实施端到端语义而非新增同名类型；缺失条件律先实现 K1–K4，不在旧区间上凑点值。每个 PR 引用 Issue/K，包含实际调用链、验证命令/结果、限制、删除项和剩余；不能把编译、诊断或旧服务器版本当完成。计算正确不等于持续经营；记录实际搜索覆盖、补单、挂单覆盖、无单原因及净财富。
4. 自查 diff；高影响数学、风险、账务、发送、恢复由独立审查者检查公式与实际调用链，给 PASS/FAIL/NotVerified。对失败继续修复同一目标，不反复提出新架构。只有同版完整合格后由负责人请求维护者批准部署；不要通过提前实盘寻找尚未实现的逻辑。真实现场验收由 #408 记录。
5. 在预算结束/换上下文时更新 IMPLEMENTATION_STATUS 顶部与任务 Issue：已完成、证据链接、意外发现、决定及理由、阻塞、下一条可执行操作。不要重写完整合同或新增重复计划文件。任务只有验收成立才标完成；无法取得证据明确 NotVerified。

支持 Codex Goals 的版本可为一个已解阻的里程碑设置 /goal：实现该 K 的真实消费者并通过其明确验收，保持全部约束；未通过继续沿证据修复，遇批准/依赖/资源阻塞更新状态并停止。Goal 不授予真实发送权限。禁止把“继续改进项目”设为无限目标。

方法来源：[OpenAI Harness Engineering](https://openai.com/index/harness-engineering/)、[Execution Plans](https://developers.openai.com/cookbook/articles/codex_exec_plans)、[Symphony](https://openai.com/index/open-source-codex-orchestration-symphony/)、[Codex Goals](https://developers.openai.com/cookbook/examples/codex/using_goals_in_codex)。只借鉴仓库知识源、任务依赖、隔离工作区、证据闭环和可恢复计划；不新增运行系统。
