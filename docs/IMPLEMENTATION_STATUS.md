# 实现状态与实机证据

规范性目标以[最终设计](FINAL_SYSTEM_DESIGN.md)为准；本页只记录已有证据与待验收状态，不定义第二套算法。

本轮审查源码基线为 [7f138e9](https://github.com/highfreqymjz/binance-usdc-mm/commit/7f138e9559c4fef1df893451a0ff8111509917fe)（PR #329）。后续设计文档提交不构成源码实现或实机通过。

| 范围 | 已有证据 | 仍需完成或核验 |
|---|---|---|
| 公共模型 | 已有指数 Hawkes、解析梯度、平方根增量估计、公共学习候选；真实数据建模及模型安装已有历史报告 | 观测通道/批次合同、重新校准、公共实时解析更新和正式增量发布 |
| 自身执行 | 动态 FIFO、命令身份及联合分支已有基础 | 观测—执行桥接、单代际压缩、多单相关性、真实执行校准 |
| 过滤 | #329 Mac 单帧耗时 1.31 s→0.145 s、构造后继 1,715,438→45,480；前后 escaped_tail 均为 1.0 | 迁移实时公共过滤、分离双侧近似与遗漏、条件风险敏感测度、持续吞吐 |
| 经济控制 | CARA 与局部候选求值已有；历史真实 Shadow 未取得可用可比较 Keep/Post 证据 | 有效续值、尾部认证、动态域和正式经济资格 |
| 异步 | Shadow Worker 已存在 | Real 同步消费者迁移、统一策略发布和适用域复验 |
| 部署与恢复 | 单 ELF、增量构建与上传、首次配置入口已有基础 | 原子无回放恢复、跨模块兼容、正式账户 Shadow 和目标机验收 |
| Real 与盈利 | 无本轮通过证据 | 独立授权及真实识别、实际经营净收益 |

真实证据来源：[Issue #328](https://github.com/highfreqymjz/binance-usdc-mm/issues/328)、[PR #329](https://github.com/highfreqymjz/binance-usdc-mm/pull/329)、[历史东京 Shadow 报告](evidence/2026-11-24-frontier-release-shadow.md)。Mac 单帧对照不是东京持续实时验收。原版本状态记录可在 [7f138e9 的 Git 历史](https://github.com/highfreqymjz/binance-usdc-mm/blob/7f138e9559c4fef1df893451a0ff8111509917fe/docs/IMPLEMENTATION_STATUS.md)查阅。

所有新合同条目目前须按[验收](MATHEMATICAL_ACCEPTANCE.md)逐项重新取得证据；不把旧物理模型的校准资格、单帧结果或历史部署成功直接转移给新观测模型。
