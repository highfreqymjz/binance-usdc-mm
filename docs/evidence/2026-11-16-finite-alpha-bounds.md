# 同一 alpha family 的有限表示区间界与旧后端退役

> 历史归档。下文保留当时的版本、命令与实测结果。当前目标见[最终设计](../FINAL_SYSTEM_DESIGN.md)，实现进度以[实现状态](../IMPLEMENTATION_STATUS.md)为准。

> 证据索引（2026-11-20）。有限支持的误差界，可用于估算经济比较中数值误差的影响。 下文的日期、SHA 和运行结果按原记录解释。[当前实施状态](../IMPLEMENTATION_STATUS.md)

基线 `be9dac1`，交付在 #146。对应最终设计 §7.2–7.6、§14.3、§19；不改变生产资格或交易授权。

## 实现与可声称范围

现有 `evaluate_alpha_family` 在同一已验证、不可变 family 内计算可选 `finite_bounds`，没有第二求值模型。输入 binary64 质量按其精确归一化值形成守恒 MassBox；每个观察汇总全部隐藏来源后选择一个共同后续策略。整个 box 的合法性必须成立；未证明的边界、正概率未知后继、非精确守恒矩阵均不给界。中心遍历和可选区间遍历共用调用方总节点预算。

`AlphaFiniteTarget::RepresentedFiniteFamily` 仅指存储的二进制矩阵、财富系数和已证明 guard 下的有限问题。它不包含生成这些系数的舍入误差、上游 `branch.mass * p_theta`、连续过程离散化、真实统计、候选外范围、同核路径风险或一般退出执行误差。原 `error/lower/upper` 仍为 None，生产 `joint_finite_operator_error` 等缺口继续有效。

Runtime 的 Full/Restricted/Gated 和固定 T 后 g 已接入可选界。Gated 新增风险缺少整 box 优势证明时保持未知；保护性职责不因此被转换为风险授权。

## 审查消除的反例

- 对一个共同观察，隐藏状态分别取最大会虚增价值；检查要求共同 continuation，有限值为 1.5 而非 2.5。
- 输入质量 `[9,1]` 的中心值沿用未归一化语义，有限证书显式为归一化目标，不能混报。
- 非精确守恒的存储概率行不使用旧 1e-10 容差冒充数学守恒；零质量不可达分支只在守恒约束能证明时跳过。
- 合法值 `1e308` 的旧 dual 公式可能先形成 `2e308`。改用稳定等价式；若纯区间中间值无法表示，使用已验证守恒凸组合的系数凸包界。模型支持错误不被捕获或忽略。
- 七个 θ 的等质量与 `loss=resource=0.1`，实际 n−1 前缀重建后浮点期望为 `0.1.next_up()`，与精确等号 guard 不一致。当前没有完整浮点桥接时撤回多 θ 非零损失终端证书及多 θ 动作支持证书，返回 None。单 θ 0/1 与全 θ 零损失的精确子类仍可验证。**混合后验的一般桥接仍未完成，不能把这个限制当最终产品边界。**

## 旧代码清理

删除无工作区调用的 `joint/ctmc.rs`、模块声明和零引用 `action_domain::Dependencies`，更新市场及数学验收引用。旧 CTMC 的三个自有检查随该后端退役，不移植为新系统证明。实际 `FiniteJointProof → finite_generator_row` 和动作域 `Domain/Slot/IntegerAxis` 调用保留。

## 实际核验

本机 Darwin arm64、锁定 Rust 工具链；固定输入 Core 检查，无 CI、策略模拟或真实订单。

- `cargo test -p mm-core --lib --offline alpha_family_invariants`：7/7。
- `cargo test -p mm-core --lib --offline joint_notification_invariants`：37/37。
- `cargo test -p mm-core --lib --offline runtime_invariants`：20/20，包含三套 Runtime 值均取得有限界且生产缺口保持有效。
- `cargo test -p mm-core --lib --offline cell_enclosure_invariants`：4/4。
- `cargo test -p mm-core --lib --offline candidate`：2/2，动作域保留检查。

- `cargo check --workspace --all-targets --features offline-tools --locked --offline`：PASS。
- `cargo check -p exchange-connectors --bin exchange-connectors --no-default-features --locked --offline`：PASS。
- `cargo fmt --all`、`git diff --check`：PASS。

目标 Linux 尚未覆盖本批。连续 t/X/r、源观察实验一致性、完整动作域、首次路径越界、真实自身订单未来经济资格和最终 §16 均未闭合，相关 Issue 继续 OPEN。
