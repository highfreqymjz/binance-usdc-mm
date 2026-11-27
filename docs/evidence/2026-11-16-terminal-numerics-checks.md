# 终态、数值界与完整候选核验

> 历史归档。下文保留当时的版本、命令与实测结果。当前目标见[最终设计](../FINAL_SYSTEM_DESIGN.md)，实现进度以[实现状态](../IMPLEMENTATION_STATUS.md)为准。

> 证据索引（2026-11-20）。终态处置与候选覆盖，供检查带库存行动的财富误差。 下文的日期、SHA 和运行结果按原记录解释。[当前实施状态](../IMPLEMENTATION_STATUS.md)

本记录对应 PR #146 在 52cfd95 之后的源码变更；提交 identity 由 Git 历史与 PR head 给出。目标仍为 FINAL_SYSTEM_DESIGN §3–7、§9–10、§14–16、§19。以下不是完整产品或真实经济资格证书。

## 实际实现

- Core 将先到的累计终态保存为必填 `terminal_reports`。逐笔成交未齐前保留订单、UNKNOWN 和风险占用；只用真实 Fill 记账。ACK、拒绝改单、改单换代与迟到 Fill 交错时不撤销真实经济事实；无法匹配的代次进入核账/模型故障。恢复保留终态欠账。
- Joint law 将终态已知事实与尚缺 Fill 分离为 `KnownTerminalClaim`。通知参数为 θ×phase；到达策略和同订单附带 echo 均须显式声明。预测、私有条件化、无消息与源缺口用同一到达 atom。Fill+terminal 不乘两个独立到达率。绑定时核对 canonical 总量、成交量、方向、价和代次。
- Hawkes 对非负积分系数、支配核和稳定性 witness 用向上包络，阈值向下包络，防止临界矩阵舍入后被误认证。Sparse Bellman 的期望未来复核次数保持上界，不能丢失 `2^-53` 的正分支。
- 整组候选先按交易所规则确定精确整数合法域，Keep/Cancel 不重复展开无关价格/数量。完整保留每层合法价量及跨层组合；容量不足整体失败，无截断。检查包含全部 70 个双层组合和 min-notional 排除边界。
- 删除 SplitMix 随机采样、延迟 `sample`、伪随机拟合检查、没有证明的 tie decay bias 百分比。旧 checkpoint fixture 删除，当前 State 21 / Release 8 / Joint law 2 / builder v6；不引入旧格式兼容读取。
- 发布脚本支持明确目标 GNU Linux/glibc 的隔离 Zig 交叉构建，并验证 ELF 架构、动态加载器、依赖和 GLIBC 要求；manifest 覆盖 ABI 与构建来源文件。构建成功和目标运行分别记录。

## 本机实际定向检查

环境 Darwin arm64，Rust 1.99.1，锁定且离线 Cargo。每条命令均为固定输入 Core、协议或数学不变量；未运行 CI、交易仿真或真实下单。

| 命令过滤范围 | 结果 |
|---|---|
| `cargo test -p mm-core --lib engine:: --locked --offline` | 45/45；含 Core 学习17、wire6、wealth21、journal1 |
| `cargo test -p mm-core --lib joint::belief_qvi::joint_notification_invariants --locked --offline` | 26/26 |
| `cargo test -p mm-core --lib joint::numeric::stability_tests --locked --offline` | 3/3 |
| `cargo test -p mm-core --lib joint::hawkes::tests --locked --offline` | 5/5 |
| `cargo test -p mm-core --lib sparse_bellman_invariants` | 9/9，owner 实际执行 |
| `cargo test -p mm-core --lib --features offline-model-tools runtime_invariants` | 17/17，owner 实际执行 |
| `cargo test -p mm-core --lib candidate_invariants` | 2/2，owner 实际执行 |
| `cargo test -p mm-core --test safe_exit --locked --offline` | 12/12 |
| `cargo test -p exchange-connectors --lib session::recovery_continuity_tests --features offline-tools --locked --offline` | 7/7 |
| `cargo test -p exchange-connectors --lib learning_report::tests --features offline-tools --locked --offline` | 7/7 |
| `cargo test -p exchange-connectors --lib release_calibration::timestamp_tests --features offline-tools --locked --offline` | 4/4 |

最终 `cargo check --workspace --all-targets --features offline-tools --locked --offline`、`cargo fmt --all -- --check` 与 `git diff --check` 均通过。`engine_learning_tests` 和 `release_calibration::tests` 两个误写过滤器曾匹配零项，未计为验收；已用上表实际模块名重新执行。

当前 checkpoint 经过真实 Rust 编码、解码和状态摘要比较。不是只改版本头。曾发现三处旧通知检查仍传成交前 mode、deadline 检查仍期待不一致 T 取较小值、状态版本断言未升级、fixture 模式签名未含新增终态字段；均修正固定输入并保留生产校验。失败后重新运行上述相关组并通过。

## 未解决范围

一般多新 Fill 报文、缺口终态重发、并发 IOC、权威终态查询与私有通知的完整联合恢复尚未闭合。连续 t/X/b/r 的价值求值与认证误差、完整动作域的经济支持/外部差、同 K 隐藏首次越界/强平/ADL/跨 Funding/失联与一般退出仍有实质缺口。

没有真实自身订单统计识别或真实经济资格，没有完整模型的目标 Linux Shadow P99.9/RSS/保护恢复验收。2026-11-17 01:20:57 UTC（纽约仍 11 月16日）目标只读复查仍运行旧 release、ModelUnavailable/public collection，累计重启8次且出现入站过载。不得据此关闭 #107 或对应子 Issue。
