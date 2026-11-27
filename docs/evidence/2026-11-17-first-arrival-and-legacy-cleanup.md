# 2026-11-17 联合传播、区间与旧经济门清理核验

> 历史归档。下文保留当时的版本、命令与实测结果。当前目标见[最终设计](../FINAL_SYSTEM_DESIGN.md)，实现进度以[实现状态](../IMPLEMENTATION_STATUS.md)为准。

> 证据索引（2026-11-20）。首达与旧路径清理，供核查预测器和行动价值实际调用的算子。 下文的日期、SHA 和运行结果按原记录解释。[当前实施状态](../IMPLEMENTATION_STATUS.md)

## 身份与边界

基线 `fbf5ac9c5bfc43ae918eab68d0242fce65bd774d`，PR #146 已合并，PR #145 已关闭。本记录随本次源代码提交交付；最终代码身份为包含本文件的 Git 提交。设计依据：FINAL_SYSTEM_DESIGN §3–7、§9、§16、§19；关联 #96/#110/#58/#91/#107。

**这批代码不是完整 §16 交付。** 资格拒绝未被替换为 true，Unknown 没有填零，未关闭任何仍缺验收的 Issue。未执行真实交易、目标机部署或账户变更。

## 实际实现

### 首次到达

`belief_qvi.rs`、`belief_qvi/alpha.rs`、`belief_qvi/evolution.rs` 将策略复核期限与内部正性积分步分开。只让未收到观察的质量继续传播；首次数值观察到达分支立即停止，结果保留其数值到达时间和实际分支持续长度。正质量未被人为裁剪。

交叉审查发现并修复：若逐隐藏源独立细化网格，数值观察时间可以透露隐藏源。当前 Alpha 先对全部合法 chart 原子（含当前零质量原子）建立共同积分网格，再对所有源行使用该网格。每行只能验证正性，不能独立细化可观察时间。

**限制：** 这仍是首次到达数值求积，非真实连续到达密度证书。在线过滤使用当前 posterior 支持、Alpha 使用完整 chart 支持，两者可选择不同网格；共享物理概率律不等于有限离散算子完全一致。时间求积、分裂、压缩和连续观测误差仍未认证。

### 字段与算子误差

新增 `belief_qvi/enclosure.rs` 包围实际 Affine/非线性表达式和 Reset，覆盖 Product/条件 Quotient/Exp/Logistic/Hazard/HawkesMark/Queue。

- 指数使用区间缩放、Taylor 展开和显式余项界；对数使用二进制缩放、atanh 展开和显式余项界，不假定 libm 正确舍入。
- Hazard 包含跨年龄 knot 的所有片段；Hawkes 包含 baseline、激发记忆、直方图和无界几何尾及实际支持条件化。
- Queue 取消分支在已有容量约束下保留完整可行数量分配，对实际 rank/age、组合系数及非中心权重包围后归一化；不截断尾部。
- 条件分母不能证实严格为正、指数超出数值能力或容量不足时明确 Unknown/错误。

`qvi.rs` 的同一 Alpha DAG 递推新增 `operator_bounds`，使用输入的终端误差、逐源条件 Bellman 残差、后继期望和整域合法性检查。任何所需误差缺失时不产生该界。该界属于有前提的 family optimum，不是浮点选中策略的可执行下界；上游残差没有被虚构。`finite_operator_errors_complete` 仍未获证明。

### 持续路径区间与 Reset

`wealth.rs`、`risk.rs` 和 `belief_qvi/path_risk.rs` 对仿射漂移、全局零扩散的确定性段实施 Picard 包含检查，携带端点物理坐标区间跨段传播，使用同一物理区间包围 cash/mark 财富。不能从上一段近似 Euler 点重新开始证明。

实际存在 Reset 的物理标记、可观察标记、干预及相应有限行转换通过 `Reset::enclose` 搬运区间；跳跃财富在源区间上包围，库存变化按实际模式处理。无证明的槽位/命令重排或隐藏转换失效该区间，不能恢复为点值。终端风险使用字段区间，未把浮点终端点值视为精确。

**限制：** 一般扩散首次越界、真实 margin/强平/ADL、所有命令映射及一般退出失败分支仍未闭合。这不构成完整同核路径风险证书。

### 动作域

`actions.rs` 从当前 Core 规则、授权、盘口、现有订单/待处理身份及订单上限构建有界被动 tick/lot 域；完整保留该语法内整数组合，容量失败不截断。`action_domain.rs` 支持无新增报价资格时的 Keep/Cancel 和空域 Wait，`controller.rs` 检查分配/计数溢出。

**这是可调用的构造/绑定接口，尚未接入生产决策调用链。** 不在热路径强行全组合枚举，也不把当前快照包络当作未来全状态证书。完整授权 Reduce、跨槽位 DAG/命令排列、换侧替换、多波及未来盘口条件动作、连续复核时间与候选外 Q 上界仍缺失。报告保留明确 coverage_omissions；Core 模型支持拒绝不作为物理非法证明。

### 真实证据与生产旧路径清理

`action_evidence.rs` 导出实际已提交 Core 决策前的 `FrozenPredictor`；冻结状态包含当时核/价值/T/g/联合 posterior/活动 flow 和账户/执行/来源身份。它不等于选中动作的完整分量预测，不能用该对象或哈希铸造未来经济资格。

生产删除 FeeGate/GateTable 和 `release-plan --gate`；保留真实 post-fill predictive law，经济选择归 QVI。手续费新鲜度、合法严格被动报价、价格带、权限、资源、WAL/Fencing/UNKNOWN 与保护门仍在。删除 Catalog.gaps、SideState.gap_ticks、Price.behind_slot、manifest ladder 字段；每订单价格独立表达。

## Schema

State **27**、Release **11**、Joint law **4**、builder **v12**、Action evidence **v4**。删除旧配置/档距字段并拒绝其解码；v4 predictor 必填，显式 null 表示不可用。没有重写旧资金/WAL 证据，没有兼容适配壳。

## 实际检查

在本地 Darwin 工作树执行：

```
cargo check --workspace --features offline-tools --locked --offline
git diff --check
```

最终生产编译成功，13.11 秒，无编译警告。生产 Rust 已格式化；通过逐个 `#[cfg(test)]` 项与基线内容比较确认未修改既有测试。源码静态交叉审查确认共同网格修复、奖励没有新增重复计账、operator_bounds 没有被提升为生产资格。

**未修改或运行测试/CI。** 已删除 API 的历史测试构造器和 fixture 尚未迁移，不能声称 all-targets 编译通过。原有未提交 Kani/TLA 验证工作未纳入本次提交。

## 剩余关闭条件

1. 任意连续 t/X/b/r 的状态/观察输运、真实局部到全局误差及可执行策略界。
2. 完整状态索引动作包络、授权 Reduce/依赖/复核时间、候选外绝对 Q 上界。
3. 一般随机路径首次越界、保证金/强平/ADL 与 T 后实际退出 g。
4. 选中动作的真实前瞻分量预测、删失/采样合同、联合统计支持和未来经济资格。
5. 最新 Linux 完整 Decision Shadow、真实 QVI P99.9/RSS、WAL/保护/恢复及获授权账户证据。

旧目标机公共采集和旧 ELF 加载记录不覆盖本次源码；本次未产生最新目标 Linux 运行证据。
