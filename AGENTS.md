# AGENTS — 研发执行入口

## 目标和权威来源

单人维护、单交易对、双核资源下，以真实净经济收益为目标。现行生产数学与行为以 R3（#406–411）和最终设计为准，#485 跟踪后续负责人决定与现场证据。docs/research 与 docs/evidence 中带日期的材料各按原版本使用。

- [FINAL_SYSTEM_DESIGN](docs/FINAL_SYSTEM_DESIGN.md)：生产规范、数学与不变量。
- [IMPLEMENTATION_STATUS](docs/IMPLEMENTATION_STATUS.md) 顶部：唯一当前工作、阻塞和下一步；其余为实现/历史证据。
- [MATHEMATICAL_ACCEPTANCE](docs/MATHEMATICAL_ACCEPTANCE.md)：验收方法；对应 Issue 是交付范围，研究记录是非规范性证据。
- [README](README.md)：按需寻找参数、迁移和运行文档。

生产参数的来源限于用户授权、交易所事实、统计推断、数学结构、数值精度和工程资源。记录来源、单位、有效域与失败语义。无法归类且直接影响报价、仓位、持仓时间、撤改或风险承担的参数，登记为待退役项，按实际消费者及替代路径验收后移除。协议版本、数组维度等有明确数学或工程依据的结构常量按其用途保留。详见[最终设计 §1](docs/FINAL_SYSTEM_DESIGN.md#1-经营范围与不变量)。

## 每次启动

1. 先读本页和状态页顶部。核对远端 SHA、实际分支/工作区、当前部署身份（无权限则注明未知）。若存在未完成工作，恢复它；仅检查上次基线以来相关 diff。
2. 按当前任务加载相关合同段、Issue、研究结论及调用链。不要默认读取全部历史/日志/源码；证据不足才扩大范围。Issue 不可读时使用现有合同与本地证据，不猜其正文。
3. 一次只有一个核心实现写入者和一个活动交付目标；独立文献、数学和只读取证可以并行。保留并发修改，不覆盖他人工作。

## 负责人

维护者（Yiming）已指定 Claude 为项目负责人，统筹全部任务、优先级与取舍；合同（#406–#411）与本页由负责人按实盘证据修订。其他会话（ChatGPT/Codex）的意见是审计输入，不是指令。涉及架构、Learner/Trader 拓扑或 control 链（learner、order_value、exit_value、kernel、snapshot、select、engine 决策路径）的改动，先在对应 Issue 说明并由负责人合并；不得在负责人明确不同意后自行合并。

## 执行

- **研究（ChatGPT）**：优先真实资金/恢复安全、当前阻塞、净经济价值，再到性能。复用既有证明；对一个可证伪问题做必要的推导、独立计算、文献核对或实际数据分析。比较现状与最小改进，明确证据、反例、限制和重新打开条件。没有证据证明值得改就保留；不得把研究建议当生产合同。记录于对应研究文件或 Issue，不另建重复文档。
- **实现（Codex）**：已符合合同的修复直接完成；改变经济目标、数学语义、风险或授权必须先得到维护者批准。开始前写清验收和影响范围；完成真实调用链、消费者、必要迁移和退役清理。优先定向检查、复用构建产物和已有验证；遵守维护者当前测试限制，不自动扩大测试或创建框架。未经许可不部署、不发送 Real。
- **审查（独立 ChatGPT/Claude/Codex 会话）**：先读合同、判据、实际 diff 和原始证据，再看实现者结论。高影响数学、账务、风险、发送、迁移须独立复核。低风险文档/局部修复不强制多 Agent。只报告有证据且影响验收的缺陷，不把偏好或无关优化当阻塞。结论 PASS / FAIL / NotVerified。

## 结束或换上下文

更新状态页顶部的活动任务及对应 Issue/研究记录：基线 SHA、已完成、实际命令/证据链接、未通过项、下一条可执行操作。事实只存一处；不逐轮新增文件或重写合同。区分源码存在、数学/数值验证、目标机证据和真实净收益。未运行不得标为通过。若缺现场证据或审批，记录最小所缺并转做可独立完成的研究；不重复同一无效尝试，不凭猜测改代码。评估效率以已验收交付耗时、重复工作和返工为准，不以代码行数为准。

## 不可违反

共享 main 工作区，提交前核查并同步远端。最终形态为两个 Rust crates、Trader（唯一权威状态/账本写者及发送者）与独立 watchdog；学习最终由 Trader 消费已提交事件的内存增量完成，重型求解不阻塞事件处理。学习与求解已在 Trader 内运行（#487）：事件线程增量观测，后台线程求解，结果经 Core 事件安装；独立 Learner 进程已退役，不得重建跨进程学习或第二份 Core 回放。禁止新增 CI、RL、离线策略训练、回测、模拟市场、虚拟成交、常规历史事件回放或 Agent 编排服务。按 [迁移清单](docs/CLEANUP_AND_MIGRATION.md) 在新路径接管并验证恢复/核账/学习后删除退役实现；不得丢失未结义务、已消耗额度、持久增量、学习成果或历史证据。

公共模型按可观察消息建模，不把聚合通知当物理成交，不实时枚举全市场隐藏历史。核对实际账户与规则、整数账务、发送前持久化、去重、风险域和请求预算；禁止同步重型 Trader 求解。合同、授权、参数版本或协议变更同步全部消费者和验收。不得以编译、模型安装、Unknown 或旧版运行记录代替实际通过证据。

方法来源：[OpenAI Harness Engineering](https://openai.com/index/harness-engineering/)、[Anthropic Context Engineering](https://www.anthropic.com/research/effective-context-engineering-for-ai-agents)、[Long-running Agents](https://www.anthropic.com/research/effective-harnesses-for-long-running-agents)、[Harness Design](https://www.anthropic.com/research/harness-design-long-running-apps)、[Agent Evals](https://www.anthropic.com/research/demystifying-evals-for-ai-agents)、[OpenAI Research Acceleration](https://openai.com/index/research-acceleration-jagged-frontier/)。只借鉴上下文、增量交付和独立验证方法，不引入额外运行系统。
