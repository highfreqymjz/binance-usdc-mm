# 连续演化接线与守恒区间核验

> 历史归档。下文保留当时的版本、命令与实测结果。当前目标见[最终设计](../FINAL_SYSTEM_DESIGN.md)，实现进度以[实现状态](../IMPLEMENTATION_STATUS.md)为准。

> 证据索引（2026-11-20）。连续演化与质量守恒，可用于核查具体支持域内的价格与成交转移。 下文的日期、SHA 和运行结果按原记录解释。[当前实施状态](../IMPLEMENTATION_STATUS.md)

本批基于 `a5b16861386cf20fb267ef496309a934820e0322`。对应最终设计 §3.4、§5.4、§6.2、§7.2/7.4、§19.2；没有修改最终规范或放宽生产资格。无 CI、交易模拟、真实下单。

## 实际修改

- Engine → Artifact → JointKernel::condition_received_with_projection 统一推进连续状态和 point 消息证据；删除收包后再补整段扩散的 `condition_joint_features` 路径。每子步重新计算随连续价格、年龄和 Hawkes 状态改变的危险率。
- 中间求积坐标保持隐含；端点只条件化该来源真正提供的坐标。权威订单绑定在消息更新后、端点选择前执行；重复通知不再推进时间或再次计算似然。
- 零时长连续传输为恒等传输，保留条件 θ/物理风险分组，不拆成纯 θ 分支。
- `qvi::cell_enclosure` 实现守恒联合概率箱上的上下积分界与条件 Bellman 运算：精确检查 Σlower≤1≤Σupper，使用向外舍入的 LP 对偶，MustLegal 才能提供可执行下界，MayLegal 仅进上界；未识别正概率分支保持 Unknown；候选外界单列。
- Builder 身份 v9、continuation 算法 `joint-coupled-alpha-fixed-exit-v7`。wire 字段未改，仍 State23 / Release10 / Joint law3。旧 continuation 算法不能静默复用。

## 实际执行

Darwin arm64，锁定现有 Cargo.lock、offline，工具链沿本地记录 Rust 1.99.1。

| 命令 | 结果 |
|---|---|
| cargo test -p mm-core --lib joint_notification_invariants --locked --offline | 36/36 |
| cargo test -p mm-core --lib runtime_invariants --locked --offline | 18/18 |
| cargo test -p mm-core --lib cell_enclosure_invariants --locked --offline | 4/4 |
| cargo test -p mm-core --lib engine:: --locked --offline | 46/46 |
| cargo test -p exchange-connectors --lib session:: --features offline-tools --locked --offline | 11/11 |
| cargo check --workspace --all-targets --features offline-tools --locked --offline | PASS |
| cargo fmt --all、git diff --check | PASS |

关键反例包括随 x 漂移而变化的第二子步危险率、无覆盖通知丢失质量、连续财富只计一次、零时长条件风险组、额外最小 subnormal 概率质量、非凸 guard 跳跃、缺少算子误差和正概率未知子节点。

## 明确保留的阻断

这不是任意连续 V(t,X,b,r) 的完整实现，也不产生生产资格。过滤仍使用有限 cubature；连续密度、支持截断、时间/空间/压缩误差尚无通用证书。单子步 silent 路径与控制共用实际算子，但自适应多子步过滤与一步控制不能据此声称端点 law 完全相同。预测控制仍使用全部配置观察轴，实际过滤按 source 选择轴，完整观察实验合同还未闭合。

Cell 运算只证明给定有效联合质量/奖励/guard/后续政策界时的条件推论；真实 K 的区间证书、cell 覆盖和实际执行政策证书尚未接入，明确 `production_qualified=false`。没有将 Unknown 置零、没有以经验网格差当严格误差。

真实自身订单统计、完整合法动作与 scope gap、隐藏首次风险越界/强平/ADL/断线、一般固定 g 与完整目标 Linux QVI Shadow 仍未完成，#96/#110/#58/#107 不能关闭。目标 Linux `a5b1686` 的加载验证见单独 Linux 记录，不覆盖本批新源码。
