# 实施协调与交接

唯一目标：[最终设计](FINAL_SYSTEM_DESIGN.md)。当前证据：[实施状态](IMPLEMENTATION_STATUS.md)。本页只列未完成任务、归属与合并门；已通过的局部改动不再保留为待办。GitHub [#51](https://github.com/highfreqymjz/binance-usdc-mm/issues/51) 总控，#52–#58 为任务入口。

**更新：2026-11-13**；共享基准 `main` (SHA `12ace44`)，**三个协作分支已全部集成并推送到 `origin/main`**：

- ✅ **集成 agent** (P7 runtime/kernel、P8 model/release、P9 oracle/feed、P10 solver/statistics/simulator)：`integration/system-20261113` + `integration/models-20261113` 已合并到 main
- ✅ **运行时 agent** (发送闸门竞态、执行/恢复/资金安全)：`fix/integration-dispatch-fence` 已合并到 main
- ✅ **仿真与文档 agent** (仿真账务、文档更新、旧 issue/PR 清理)：`agent/91-sim-rounding` 已合并到 main

模型框架冻结；任务分配不授予真实账户或资金实验权限。

## 本轮已完成的工程修复（已合并到 `main`）

| 提交 | 内容 |
|------|------|
| main 历史 `80fab77`–`6a264df` | clippy 修复、观测类型去重、FeeSchedule 符号化、account-economics 集成、anyhow 升级、D6 热路径测试 |
| `a61e2bc` | P7 runtime/recovery 整合，保留 P10 财富/保证金修复 |
| `bfe1326` | 统计数学合并，保留共享时间分割与模型拟合 |
| `bb2e195` | 求解器数学合并，保留领域感知模型发布估计 |
| `efd7553` | P8 模型管线合并，保留 main 财富、简化费用语义 |
| `f24c8f8` | mm-sim 财富按累计精确现金残差估值 |
| `2c8bca5` | 整合编译修复 |
| `c58669c` | 清理 clippy/fmt 问题（移除未使用 review_ns、修正 negated comparisons、添加 ModelRebuild 类型别名、移除死代码） |
| `216e0b6` | 升级 rustix 1.1.4 → 1.1.6，修复 RUSTSEC-2026-0486 |

工程门当前全部绿色：`cargo fmt --all -- --check`、`cargo clippy --locked --workspace --all-targets -- -D warnings`、`cargo build --locked --release --workspace`、`cargo doc -D warnings`、`cargo audit`（rustix 已修复 RUSTSEC-2026-0486；其余 `paste` unmaintained 警告无可用修复，可接受）。

## 当前未完成任务（按阻塞严重度）

| 编号 | 任务 | 阻塞点 | 归属 |
|-----|------|--------|------|
| P0-1 | 量化七项误差预算 (`qvi.rs:482`) | 给出确定性上界或显式 `UNSUPPORTED` 证据 | 模型 |
| P0-2 | 修复并启用两个执行闭环反例 (`driver_e2e_tests.rs:800,836`) | 验收持续报价/成交/对账/恢复/deadman | 运行时 |
| P0-3 | 打通录制事实→训练序列→拟合→Program→正式 Release | 核对线上/离线信息集、决策优势门 | 模型 |
| P0-4 | 修正 Keep 大小写不匹配 (`qvi.rs:942` vs `"keep"`) | 统一动作 ID 规范 | 模型 |
| P0-5 | 完善观测训练链 | `batch_signature` 编码成交方向/数量/队列，离线/在线同一 condition 路径 | 模型 |
| P1-1 | 构建独立参考实现验证 Hawkes/Bayesian/QVI 算子 | 解析小问题、高精度独立实现 | 模型 |
| P1-2 | 实现预序贯联合评分管线 | 冻结模型、真实数据、基准对照、校准、尾部分析 | 模型 |
| P1-3 | 替换 mm-sim 占位基线 | 真实 Simple/Inventory Sensitive Maker、成交累计单调性 | 仿真 |
| P2-1 | 真实账户费率/产品/权限证据采集 | Binance USDC 永续实际 FeeSchedule、资金费、杠杆层级 | 运维 |
| P2-2 | 目标 Linux 服务器延迟证据 | Receive→Proposal P99.9、故障演练、deadman 实测 | 运维 |
| P2-3 | 执行识别性报告 | 兼容 L2 队列路径、延迟/费用假设、Shadow 价值区间 | 经济 |
| P2-4 | 完整可追溯矩阵 | 设计条款→函数→测试→证据→责任人→PASS/FAIL/UNKNOWN | 文档 |

## 已发现的错误方向（历史，已处理）

1. `9c9cee0` 的 E/G 完成声明过早 → 已在本轮修正经济工具算术，但仍缺封口账户数据管线
2. `562b588` 的 D1–D7 完成声明过早 → 参数化模板虚拟改价反例、重启后验、跨任务恢复仍未闭合
3. `22dc590` 的合成适配测试只证明现有 registry/worker 和故障传播 → 不能宣称第三协议已可查询/下单/对账

## 交接与合并门（后续 PR 遵循）

每个后续任务在对应 issue 保留认领、SHA、精确文件、接口/时钟/单位、失败语义、反例与实际命令结果。冲突交统筹裁决；非作者交叉审核后按依赖集成并重跑完整工程门。真实公开、私有只读、受限执行和连续经济证据分开记录；无数据不填零，无权限不下单。完成判据以最终设计 16.3–16.4 和 [执行安全验收](EXECUTION_SAFETY_ACCEPTANCE.md) 为准。

---

## 本轮验收记录 (2026-11-13 整合完成)

| 验收项 | 结果 | 备注 |
|---|---|---|
| `cargo build --locked --workspace` | 通过 | |
| `cargo clippy --locked --workspace --all-targets -- -D warnings` | 通过 | |
| `cargo fmt --all -- --check` | 通过 | |
| `cargo doc -D warnings` | 通过 | |
| `cargo build --locked --release --workspace` | 通过 | |
| `cargo audit` | rustix RUSTSEC-2026-0486 已修复；其余 `paste` unmaintained 无可用修复 | |
| `cargo test -p mm-sim` | 通过 | mm-sim 完成 |
| `cargo test -p exchange-connectors --lib daemon::overload_tests` | 通过 | p4-hardening 验收通过 |
| `cargo test -p exchange-connectors --lib daemon::public_restart_tests` | 通过 | p6 recovery 验收通过 |

---

**基准 main**：`origin/main` = `12ace44`  
**下一步**：按 P0–P2 未完成任务顺序处理 issue，并同步更新文档与设计
