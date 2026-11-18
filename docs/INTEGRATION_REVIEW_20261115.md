# 2026-11-15 历史更新集成记录

> **归档提示（更新于 2026-11-18）**：此文仅记录 2026-11-15 的集成背景。可执行最新需求、Owner 和资格状态以 [Certified QVI 实施路线](CERTIFIED_QVI_IMPLEMENTATION_ROADMAP.md)、[最新实施状态](IMPLEMENTATION_STATUS.md) 为准；不得基于此历史 PR/编译证据关闭任何生产 Issue。


**历史审查快照，不是当前进度或验收权威。** 最新规范见 [FINAL_SYSTEM_DESIGN.md](FINAL_SYSTEM_DESIGN.md)，当前状态见 [IMPLEMENTATION_STATUS.md](IMPLEMENTATION_STATUS.md)，Agent 并行安排见 [AGENT_IMPLEMENTATION_PLAN.md](AGENT_IMPLEMENTATION_PLAN.md)。历史 PASS 只适用于记录的 SHA/环境，不可用于 PR #145 或目标 Linux 完整模型验收。

本记录覆盖 PR #132–#141、本地 main 的三个运维提交（02ab72d、ea96a95、012d190）及本地 feat/96-release-readiness-pipeline-20261115 的 b5d809f、bedd43b。#132 包括复查时获取的 8733e7d（每侧共享价格轴）。最终设计仍是唯一规范；本记录不代表模型或真实账户验收。

## 集成处理

- 保留生成式 Release、逐动作真实证据导出/评分与模板校准；生产 Session 继续使用更严格的 Core `admit`。生成式构建暂不支持自身订单资格输入，显式拒绝该组合，避免静默忽略证据。
- `verify-release --action-evidence` 将同一份自身订单数据传给重算校准；生成式报告明确记录空动作证据。
- `status --socket` 与 `status --state-dir [--watch]` 合并为一个命令，两种来源互斥；保留独立只读 monitor。
- 保留既有阶段统计及新增 receive-to-stage 统计，合并为 27 个槽位；修复告警 Severity 调用与模型切换的 private_fill_delivery_ns 迁移。
- Real launcher 同时保留配置/模型身份检查、WAL 恢复、退出报告和绑定 config SHA 的独立用户授权检查；Real 服务失败不自动重启。
- 不可变发布包补齐 Real stop、watchdog run/stop 和 mm 运维入口；开发安装器修复临时目录、bin 目录与 offline 二进制哈希。
- 最新价格阶梯门控与既有资金授权、绝对 T、持仓期限和 funding 检查同时保留。

## 验证环境与范围

环境：Darwin arm64，rustc 1.99.1 (58cf8f9c3 2026-10-13)。集成代码基点 c8bb923；后续提交只补充部署脚本和本记录。没有模型发布 SHA，也没有交易授权。

- `cargo check --workspace --all-features --all-targets --locked`：通过。
- `cargo fmt --all -- --check`、`git diff --check`：通过。
- deploy/bin 下 11 个 Bash 脚本 `bash -n`：通过。
- `cargo test -p exchange-connectors --lib alerts::tests:: --locked`：6 项通过。
- `cargo test -p mm-core --lib joint::qvi::tests:: --locked`：9 项通过，覆盖固定 T 远端排名、共同因子、multi-event bound、候选门控与后验插值。

没有运行 CI、部署服务或发送真实交易。目标 Linux 构建/安装/保护、Binance 新接口响应、真实自身订单资格、重启后成熟标签连续性及 P99.9 全链路耗时：NotVerified。学习存储达到容量时停止追加并报告；已有 PR 标注的能力限制继续存在。

## 历史分支

feat/joint-bayesian-state-recovery、integrate/remote-updates、integration/shadow-sim-cleanup-20261114、p0/hot-path-error-budget-fixes 含旧设计/旧接口提交，不能直接重合并。相关现代能力以当前 main 与本次最新 PR 为准；这些历史分支没有删除或改写。

## 第二轮历史分支整合（非自动 CI）

继续整合 PR #142（学习 KPI/markout 恢复）、#143（敞口时间预算/保证金越界锁存/退出失败分支）、#144（生成式 Release 使用真实动作资格），以及 a27517d（盘口不平衡排除自身订单）。集成代码基点 56a17ef。

复核修正：

- learning-report 的离线 feature 边界与 EvidenceReport 的条件编译保持一致，默认线上构建可编译。
- Maker 身份没有交易所字段时为 NotVerified，不从 reduceOnly 推断。费用未知、非零库存却缺少估值 mark 时财富/优势率输出 null；空头库存按负号估值，不再被 notional 的负数量错误静默归零。包含精度余量手续费。
- 报告只统计学习文件覆盖的成交现金与库存变化，不是完整账户净财富；Funding/初始仓位/现金流未重建，决策价值与 markout 单位不同，不声称完成统计校准评分。
- markout 恢复只读 ndjson；目录访问失败、损坏 JSON 明确报错，不静默丢弃证据。停机期间无法取得的准确时点 markout 仍需单独验证，恢复后样本不能自动证明该时点可观测。
- 敞口时间在恰好耗尽预算时锁存；check_risk 独立核对消费总量，清除 halt 不能补回预算。
- 有非零失败概率的终端退出，失败分支成本不得低于正常分支；不改变零概率旧记录的经济含义。

定向检查：新增一项固定输入 Core 不变量，核对事件应用/状态序列化恢复的敞口消费、持仓时钟、精确预算边界和归零后预算不恢复，已通过；9 项 QVI 检查通过。默认及全部 features/targets 的 locked 编译检查、格式及 diff 检查通过。仍无 CI、部署、真实 Binance 或账户验收。

第一轮关于生成式校准拒绝自身订单资格的限制由 #144 统一资格评分流程替代；没有真实证据时仍不能产生合格风险动作。
