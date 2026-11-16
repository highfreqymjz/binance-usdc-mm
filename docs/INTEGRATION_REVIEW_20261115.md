# 2026-11-15 最新更新集成记录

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
