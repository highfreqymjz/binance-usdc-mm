# R4 当前实施交接（不是设计文档）

设计批准：2026-12-06。源码审计基线 [b34f5f15](https://github.com/highfreqymjz/binance-usdc-mm/commit/b34f5f158f538f83f81fb77a9700b2366969ca9d)。唯一生产合同 [FINAL_SYSTEM_DESIGN.md](FINAL_SYSTEM_DESIGN.md)。R4 是实质数学变更，不是旧 R3 的等价优化，也不意味着已实现。维护者批准设计更新，不授权部署、发单或更改现行风险/资金授权。

## 当前事实（NotVerified）

- 旧生产链已具备 Core、真实订单/账本/恢复、QR-Hawkes、条件队列/命令模型和 JointEconomicScorer → economic_core_review_from → economic_difference → 实际 Diff 的接线；继续保留可用实现。旧 value_legacy 与多项行缓存/ForecastLabel 已删除，不复活。
- 基线仍有并行修改未闭合的编译错误报告；未见该完整 SHA 编译通过、同版目标机延迟或持续盈利证据。普通公共后继仍有大量 Unidentified，需完成有依据的条件模型；旧局部赢家认证依赖 all_values_certified，仍须改成赢家自身证据。
- 旧长期日历、完整随机持时及严格余项的未完成任务不再是 R4 验收目标。不要继续实现它们；先接管真实经济功能，再删除旧消费者。R4 的共同 H 条件核、投影/参考、仿射传播及 Rollout 未验收。
- 历史实施、审计和结算研究原样通过 [切换前固定版本](https://github.com/highfreqymjz/binance-usdc-mm/tree/b34f5f158f538f83f81fb77a9700b2366969ca9d/docs) 追溯；不把旧状态/现场测量当 R4 证据。历史真实账务与授权须独立留存。

## 当前任务（仅此表）

| 顺序/责任 | Issue | 交付 | 状态 |
|---|---|---|---|
| A0 | #485/#406 | 独立 worktree、接口冻结、编译闭合、唯一集成 | NotVerified |
| A1 | #407 A1 | 共同 H 实际条件经济核/终点状态/共享矩 | NotVerified |
| A5 | #410 | 统一现金、路径风险、资本/额度、真实终端义务 | NotVerified |
| A6 | #409 A6 | 四项真实反馈及同核预测消费者 | NotVerified |
| A2 | #407 A2 | 低维参考、固定策略 Markov Reward、仿射组合及局部读取 | NotVerified |
| A3 | #407 A3 | 唯一 Rollout、局部赢家、双侧价量、Diff/补单 | NotVerified |
| A4 | #409 A4 | 非阻塞发布、实际共享/资源/延迟 | NotVerified |
| A7及所有者 | #411 | 接管后退役、独立核验 | NotVerified |
| A7 | #408 | 全部前置、明确批准后同版现场 | NotVerified |

下一步：A0 先同步当前 main 和本地分支、停止旧日历任务，安排每个共享文件唯一写者，冻结共同 H/投影/奖励/责任/发布接口并恢复完整编译；A1/A5/A6 同期只做已冻结接口的非冲突工作。之后 A2→A3→A4 完整接管，A7 持续独立审查。A4 非冲突基础工程可并行；任何时候禁止未批准部署。

## 更新规则

每个完成的工作包仅在此页顶部写一条当前交接：基线→结果 SHA/PR、负责文件、真实消费者、已证条件/误差、删除项、当前阻塞、下一可执行操作及 PASS/FAIL/NotVerified。旧记录由 Git 历史保存，勿累计成长篇设计文档。现场证据在 #408 与 #485 绑定实际版本。
