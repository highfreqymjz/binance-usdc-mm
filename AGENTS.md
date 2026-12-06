# AGENTS — R4 研发执行入口

先读 [唯一最终实现蓝图](docs/FINAL_SYSTEM_DESIGN.md) §0、相关 K0–K9 与 §14–17，再读 [当前状态](docs/IMPLEMENTATION_STATUS.md) 和对应 Issue。2026-12-06 后仅 R4 为活动设计。历史代码/文档/Issue 评论均不可覆盖它。

目标：单品种、每侧一张普通 Maker，唯一 Trader/Core、独立 Watchdog，真实正经济优势时连续报价、成交立即重估。保留 Marked QR-Hawkes、条件 FIFO/价格/命令、真实经济核与真实在线校准；唯一长期参考为约化 Markov Reward（共同确定 H、仿射算子传播），唯一控制为同核 One-step Rollout。停止实现旧再生周期 SMDP、Volterra、Chebyshev 长期日历、首次穿越、专用认证和缓存，正确接管后删除。禁止独立 Learner/Shadow、回测、虚拟成交、RL/策略训练、强制探索、全域 QVI、新 CI、第二优化器、固定策略阈值。真实账务、未决责任、授权、保护、围栏及持久屏障不变。无明确维护者批准不部署、不发单、不扩权。

## 任务及写入权

| Agent | Issue/独占任务 |
|---|---|
| A0 Claude/belugaming | #485/#406，集成、共同接口、文档、共享 engine/snapshot 唯一写者安排 |
| A1 | #407 A1：kernel/joint_fill，K1/K2/K3 局部经济核 |
| A2 | #407 A2：inventory、参考计算和发布接口，旧 calendar/smdp/transient 退役 |
| A3 | #407 A3：select，Live Rollout 及实际 Diff 接线 |
| A4 | #409 A4：不冲突的性能工程，A3 移交后接 select 优化 |
| A5 | #410：reward/mark_risk/quota/risk/terminal 经济和硬责任 |
| A6 | #409 A6：Trader 内 model_lifecycle/公共及私有学习 |
| A7 | #411/#408：独立只读核对，各所有者实际删除，最终现场验收 |

A2/A5/其他需要 kernel 或 engine 修改时向所有者提出明确接口 patch，由 A0 协调。禁止同一文件并行写入、共享可写 checkout、半成品直接推 main、用旧代理填新接口。先同步远端/分支与依赖；每项任务一个独立 worktree，交付前与当前 main 合并复核。

## 执行及关闭

按 #485 依赖顺序：A0→A1/A5/A6→A2→A3→A4→A7；A4 非冲突基础工程、A7 独立审查可并行。采用既有类型/消费者，不新增过渡架构。每个 PR 引用 Issue/K，给出 base→SHA、实际调用链、公式和单位、假设/局部误差、验证结果、删除项与阻塞。完整编译和最小独立数值/协议核对必要，不建新框架、不通过提前实盘找源码错误。实际性能和经济效果按 #408 同版验收。模型不确定不冒充无 Edge，局部已证正赢家不被无关未认证候选封锁，经验正不得冒充证书。

更新状态页当前记录而非累积历史，不新增并行文档。发现实质数学问题先向现有 Issue 提供反例、影响和最小修正，不自行换目标、拓扑或数学主线。由 A0 请求维护者批准后才进行部署。/goal 以当前 Issue 的具体工作包与关闭标准为准；未通过继续同一任务，依赖/资源/授权阻塞明确交接。
