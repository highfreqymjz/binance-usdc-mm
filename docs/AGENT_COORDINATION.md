# 实施协调与交接

唯一目标：[最终设计](FINAL_SYSTEM_DESIGN.md)。当前证据：[实施状态](IMPLEMENTATION_STATUS.md)。本页只列未完成任务、归属与合并门；已通过的局部改动不再保留为待办。GitHub [#51](https://github.com/highfreqymjz/binance-usdc-mm/issues/51) 总控，#52–#58 为任务入口。

更新：2026-11-10；共享基准 `main`，各 agent 后续提交尚未集成。各 agent 只改独立 worktree，交付精确提交及实际测试。模型框架冻结；任务分配不授予真实账户或资金实验权限。

本轮已完成的工程修复（已提交到 `main`）：
- `80fab77`：修复 clippy `collapsible_if`（`mm-core/src/contracts.rs:186`）+ 文档裸 URL，CI lint 恢复绿色。
- `c992681`：观测类型去重，`SupportDomain`/`ModelRelease`/`ReleaseBuild`/`delivered`/`batch_signature`/`SupportDomain::check` 从 `exchange-connectors/src/observation_bridge.rs` 移入 `mm_core::contracts`（单一事实源），`observation_bridge` 改为 `pub use` 重导出，对外 API 不变。
- `b61c21d`：`FeeSchedule` 允许带符号的 maker 返佣（负值），taker 保持非负，双向 ±10,000 bp 边界。
- `b2e24d7`：集成预先存在的 E/G 工作树更改（account-economics 离线经济工具、ProtocolBinding 绑定、fee_schedule regression、docs 更新）。
- `9004a9b`：`anyhow` 1.0.102→1.0.104，修复 RUSTSEC-2026-0190，`cargo audit` 零漏洞。
- `6a264df`：新增 `crates/mm-core/tests/hot_path_performance.rs`（D6 热路径：Engine::process 吞吐、journal append 延迟、value-cache miss 成本），`tempfile` 作为 mm-core dev-dependency。

工程门当前全部绿色：`cargo fmt --all -- --check`、`cargo clippy --locked --workspace --all-targets -- -D warnings`、`cargo test --workspace --offline`（39 套，0 失败）、`cargo build --locked --release --workspace`、`scripts/smoke.sh`、`cargo doc -D warnings`、`cargo audit` 零漏洞。

## 当前未完成任务

| 归属 | 独立工作树与文件 | 下一交付 | 验收重点 |
|---|---|---|---|
| A/B #52/#53 `complete_adapters` | `/tmp/hf-adapter`；adapter、adapters、registry、capability、execution、rest、reconcile、auth、lib；Session 待 D/F 释放 | `ProtocolBinding` 贯穿 Config/Session、发送、账户历史与恢复；第三合成协议走同一完整合同；官方能力和响应分类 | 双所 wire 单一实现、未知成本关闭新增风险、合成端到端和官方向量；现有绑定/stream 测试不证明第三协议完整 |
| C #54 `complete_runtime` | `/tmp/hf-runtime`；daemon、driver、service、auto_recovery、bootstrap、stream、broker、control、watchdog | 必需私有锚点完整性、满队列/慢 I/O/断连组合故障及停机/接管端到端复验；与泛化适配接口联调 | 旧 epoch、严格健康、clean 逻辑已有局部修复，不能只凭单包测试宣称整体恢复完成 |
| D/F #55/#57 `complete_model` | `/tmp/hf-model`；observation_bridge、market、mm-core engine/input/joint、离线发布 main；Session 后续须与 A/B 协调 | 固定 SlotPrice 排除模板虚拟改价；观测值标签与重启后验；同模型决策、误差和资源证据 | 合成完整链、无消息/乱序/部分成交/缺口、冷/热/重放等价；真实校准另列 |
| E/G #56/#58 统筹集成及独立审核 | journal、CI、示例、文档、经济工具；共享文件先与 owner 协调 | 双所可执行/应急配置、账户封口数据输入和操作演练；跨任务集成 | fmt、all-target clippy、workspace tests 含本地 TLS、MSRV 1.94、doc、release/smoke、依赖审计和非作者审核 |

## 已发现的错误方向

1. `9c9cee0` 的 E/G 完成声明过早：离线经济工具虽已接入并修正算术，还没有封口账户数据管线、真实经济与运维验收。
2. `562b588` 的 D1–D7 完成声明过早：参数化模板仍有已挂单虚拟改价反例；重启后验、完整模型输入与跨任务恢复尚未闭合。
3. `22dc590` 的合成适配测试只证明现有 registry/worker 和故障传播；不能宣称第三协议已可查询、下单和对账。

## 交接与合并门

每个 agent 在对应 issue 保留认领、SHA、精确文件、接口/时钟/单位、失败语义、反例与实际命令结果。冲突交统筹裁决；非作者交叉审核后按依赖集成并重跑完整工程门。真实公开、私有只读、受限执行和连续经济证据分开记录；无数据不填零，无权限不下单。完成判据以最终设计 16.3–16.4 和 [执行安全验收](EXECUTION_SAFETY_ACCEPTANCE.md) 为准，不在本页复制第二套规格。
