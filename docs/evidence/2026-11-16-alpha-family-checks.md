# 联合信念 alpha family：实现与定向检查记录

> 历史归档。下文保留当时的版本、命令与实测结果。当前目标见[最终设计](../FINAL_SYSTEM_DESIGN.md)，实现进度以[实现状态](../IMPLEMENTATION_STATUS.md)为准。

> 证据索引（2026-11-20）。有限动作族的价值比较，可用于核查同一行动域内的候选选择。 下文的日期、SHA 和运行结果按原记录解释。[当前实施状态](../IMPLEMENTATION_STATUS.md)

本批从 `84dcc9b0813eb115edcdcf2b2089af2876a822bb` 继续实现最终设计 §3.4、§7、§9.9、§19.2/19.4 的同模型后验移动能力。记录仅覆盖实际代码、固定输入不变量和审查结果，不是 §16 完整交付或真实交易资格证书。

- 基线代码 SHA：`84dcc9b0813eb115edcdcf2b2089af2876a822bb`；本批精确提交 SHA 同步记录在 PR #146 和总控 #107。
- 集中验证环境：Darwin arm64 / rustc 1.99.1，locked/offline；命令日志目录 `/private/tmp/mm-final-checks-20261116`。以下结果在本批最终源码上执行。
- 持久格式已迁移为 **State23 / Release10 / Joint law3 / builder v8**。State23 夹具经真实 Rust 编码、解码、摘要验证；旧 v22 已删除。
- 新的继续价值算法身份：`joint-guarded-alpha-fixed-exit-v6`。

## 1. 实际实现与调用路径

生产联合继续价值原先保存 `SparseSolution<JointPosterior>`，以精确时间位和包含后验质量的序列化状态查表。改变后验质量通常产生新的键，不能仅靠增加种子、近邻查询或插值证明新后验有合法继续价值。

本批将 `JointContinuation.full/restricted/gated` 改为 `AlphaFamily<JointAlphaChart>`。查询先定位相同观测状态和时间下可容纳实际物理支持的 chart，再提取当前质量向量求值。**删除的是该生产联合继续价值的精确后验质量查表依赖**；已有 Sparse 算子与固定退出尾部核验仍有明确用途，并未整体删除。

实际源码分工及接口：

| 路径 | 实现 |
| --- | --- |
| `crates/mm-core/src/joint/belief_qvi.rs` | 将等待动作和连续有限算子的未归一化物理路径枚举提取为共用原语；原 Sparse 路径也使用这些原语。 |
| `crates/mm-core/src/joint/belief_qvi/alpha.rs` | `JointAlphaChart`；`JointKernel::alpha_chart`、`alpha_mass`、`alpha_posterior`、`alpha_subchart`；实现 `AlphaInformationModel`，从同 K 提取观测分组、稀疏转移矩阵和同路径财富增量。 |
| `crates/mm-core/src/joint/qvi.rs` | `AlphaInformationModel`、`AlphaAction/Outcome/Entry/Terminal`；`compile_alpha_family`、`compile_alpha_domain`、`validate_alpha_family`、`alpha_family_index`、`evaluate_alpha_family`。 |
| `crates/mm-core/src/joint/qvi_runtime/alpha.rs` | full/restricted/gated 的实际业务/固定退出策略；编译、安装核验、chart 定位和在线求值。 |
| `crates/mm-core/src/joint/qvi_runtime.rs` | `JointContinuation`、模型与终端合同身份、运行准入和固定退出尾部检查的集成。 |

这不是独立添加一个无调用数学库：runtime 调用新求值器，提取器使用真实 `JointKernel` 的共用路径，继续值进入原有 Artifact/Release 与运行准入路径。模型、持久格式及 fixture 的其他迁移由总控集成。

## 2. 算子、价值族与动态合法域

每个 chart 保存物理原子及其条件分组，保留参数假设、相应记忆、订单稳定身份/代次、未完成通知与终态声明、资源状态等充分状态。后验质量作为独立输入，不进入已编译价值族的种子质量身份。

对同一个可观察结果 `o`，提取未归一化矩阵 `M_o` 和按源原子计算的财富增量分子 `w_o`。对质量向量 `h`：

```text
后继质量 h_o = h M_o
Q_a(h) = h·c_a + Σ_o [h·w_o + F(child_o, h_o)]
F(node,h) = max_{当前合法动作 a} Q_a(h)
选中策略 α_a = c_a + Σ_o [w_o + M_o α_child]
```

同一观察内的所有隐藏路径先合并，再选择一个共同后续动作。不能分别对每个隐藏原子取最大值。完整策略族以带合法性条件的决策图表示，避免先展开所有子策略的笛卡尔积；当前后验在该图上求值，并返回当次选中策略的 alpha。

动作保留原模型 ID 与内部变体 key。实际支持决定的复核时长、计划序号等变体仍经过原联合状态合法性检查。提取器结构性检查后验坐标依赖；不能证明所需线性关系时拒绝提取，不能把混合后验下的实际 K 偷换成纯原子规则。

每次对子节点求值都重新检查实际质量下的合法性。零质量分支不要求存在子策略；正质量分支没有完整可行继续策略时，对应父策略不可行。物理非法源与合法但缺失 K 的源明确区分，缺算子、数值错误或计算容量耗尽均不能转换为零价值或被静默删除的动作。传播中的正质量下溢也显式拒绝。

AlphaFamily 数据字段私有，只有只读访问器，不能克隆后修改公开节点再复用验证缓存。持久化的 family 不携带可信的验证缓存。安装核验从同 K 重新生成完整 chart、动作和边后比较；未经核验的反序列化 family 不能直接求值。full/restricted/gated 使用完整共享 chart 域，限制和盈利门槛在未来节点再次生效。

## 3. 审查反例及修复

### 3.1 已清算的零质量支持面

原集成代码在 `T` 后使用全 chart 的均匀质量判断是否已清算。若 chart 同时包含已清算与未清算原子，而当前后验只对已清算原子赋正质量，这会遗漏合法的 `resolved-disposal`，反而要求继续执行不需要的退出动作。

修复保留按源原子支持限制的 `resolved-disposal`，并以实际后验再次验证已清算。后继通过 `alpha_subchart` 只保留该动作真正可达的已清算原子；原 chart 中未清算支持所需的规定 `g` 变体仍保留。不能给永不经过的未清算原子伪造零尾部价值。

### 3.2 匹配 chart 时合并条件分组

原 `alpha_mass` 只禁止一个输入分支跨多个 chart group，却允许多个输入分支落入同一个 group 后求和。这可能改变原有分支条件风险判断。

具体反例：chart 中一个条件分组包含两个隐藏状态，概率各 `0.5`；输入后验却是两个独立的纯隐藏状态分支，质量各 `0.5`。若终端损失为 `[0,1]`、资源为 `0.6`，纯第二分支不满足原分支风险约束；错误合并后的混合损失 `0.5` 却会通过。

修复增加反向分组对应检查，拒绝把不同输入条件分支合并到同一 chart group。分组身份不能仅因物理坐标相同就被擦除。

另已修正审查中发现的错误分类：只有明确的 `RISK_OUTSIDE_SUPPORT` 风险约束拒绝才能转为动作不合法，通用 `OUTSIDE_SUPPORT` 仍为错误，结构、数值及缺模型错误继续传播；全源均不合法的内部变体可跳过，但有合法源而无算子的变体不能跳过；空隐藏状态模型返回错误而非整数减法 panic。

## 4. 固定 T、退出 g 与有限尾部

业务动作不能跨越固定业务终点 `T`；到达 `T` 后，只保留终端合同规定的退出动作。`dispose_until` 是该固定 `g` 的数值处置边界，不是新的业务授权终点。动作图按规定 ID 筛选，运行合法性检查也再次确认 key 对应的是规定退出动作。

纯原子终端求值仅用于提取系数，不能获得控制器原本不知道的信息。已有尾部证书仍要求全局 `hidden_states == 1`；实际后验还必须通过单物理分支、已知与物理投影相同、无未完成通知/声明等原有尾部条件。多个隐藏物理分支不能因各自单独可计算就被宣称整个混合可认证。

`terminal_errors_complete` 当前说明终端系数具备相应误差信息，其适用性仍受实际后验的终端 guard 限制。它不证明任意混合后验或一般清算过程都受支持。

## 5. 实际执行记录与尚待集中验证的修改

以下结果来自不同 owner 各自执行的定向命令，不应合并表述为同一最终 SHA 已全部验证。总控须在最后改动后填写集中结果。

| 执行者/范围 | 实际命令或范围 | 已报告结果 | 最后修改后的状态 |
| --- | --- | --- | --- |
| account_facts / 新求值器 | `cargo check -p mm-core --lib` | 通过；当时提取器仍在迭代，曾有未使用项警告 | 以最终集中编译为准 |
| account_facts / 固定代数不变量 | `cargo test -p mm-core --lib alpha_family_invariants -- --nocapture` | **4 passed，0 failed，213 filtered out** | 此记录不替代后续集成检查 |
| account_facts / 自有文件 | `rustfmt --edition 2024 crates/mm-core/src/joint/qvi.rs`；定向 `git diff --check` | 通过 | 总控仍需全改动格式核验 |
| learning_evidence / 提取器最初三项 | `cargo test -p mm-core --lib alpha_stencil` | **3 passed，0 failed，217 filtered out** | 此三项随后也包含于模块 32 项检查 |
| learning_evidence / 联合核模块 | `cargo test -p mm-core --lib joint::belief_qvi::joint_notification_invariants` | **32 passed，0 failed，188 filtered out**，含原 29 项与新 3 项 | 最后索引优化后待总控集中重验 |
| learning_evidence / 第四项分组反例 | `cargo test -p mm-core --lib alpha_mass_preserves_conditional_terminal_risk_groups` | **1 passed，0 failed，220 filtered out** | 与上一行合计覆盖模块 33 项，**不是一次 33 项全跑** |
| root / runtime 集成 | `runtime_invariants`，启用 `offline-model-tools` | **17 passed，0 failed**，由总控执行并报告 | 新增第 18 项后尚待重跑，以集中记录为准 |

四项求值器不变量覆盖：共同观测下禁止隐藏状态逐个最大化；同 family 接受不同质量及未归一化比例；动态合法域边界与零质量 dead child；持久化 family 必须重验且边/动作篡改被拒；缺 K 与编译/求值容量耗尽不能变成零机会成本。这些是固定输入代数与安全检查，不是策略模拟或独立盈利 Oracle。

上述 learning owner 的命令和输出由其执行记录回报。最后尚未重验的索引优化位于 `crates/mm-core/src/joint/belief_qvi/alpha.rs::alpha_mass`：预建原子键索引，代替对每个输入原子重新遍历并序列化完整 basis；保留重复键歧义拒绝，并传播序列化错误。其后若 guard 审查产生进一步修改，也须纳入集中验证，不能沿用此前结果宣称最终代码已通过。

集中验证（最后索引优化、错误分类、不可变字段与消费方迁移之后）：

| 项目 | 最终结果 |
| --- | --- |
| `cargo test -p mm-core --lib --features offline-model-tools alpha_family_invariants --locked --offline` | 4/4 |
| 同上，过滤 `joint_notification_invariants` | 34/34，包含提取器及新增 guard 分类检查 |
| 同上，过滤 `runtime_invariants` | 18/18，包含不同质量及零支持面复用同一Release且hash/节点数不变 |
| `cargo test -p mm-core --test safe_exit --locked --offline` | 12/12 |
| `cargo check --workspace --all-targets --features offline-tools --locked --offline` | 通过 |
| State23 正式夹具生成及严格字段检查 | 正式 encode/decode/digest 通过；独立两个定向检查各1/1 |
| 格式与diff核验 | 通过 |

State23 夹具 SHA-256 为 `310400edfcdcd5dc3d8441b4100bbdc20b41aa49f0c4859685334114b2f8e208`，28,395字节，sequence26，state digest `381cbe511f19ccce66b7c949f6a56b2efb398bcb1e9e12c223b78a9091718dff`。一次性helper先验证旧固定输入整体checksum/header/state SHA并恢复header中的requests_ready，再正式编码；没有改旧header版本来冒充解码兼容。helper已删除。

## 6. 未完成范围与资格限制

当前能力是**同一有限物理 chart、已提取算子及动作支持域内的任意后验质量求值**。时间、连续价格、Hawkes 记忆、资源等物理坐标仍必须属于已编译支持；不存在任意连续 `t/X/r` 的插值或误差证明。有限连续观测原子仍不能替代真实连续观测密度。

新求值器当前返回的数值误差与上下界为 `None`。已有局部误差向量不能直接充当完整质量传播、动态合法域和舍入误差证书。矩阵行和容差只用于拒绝明显不一致，不是守恒证明，也不会自动重新归一化。若要给出有效有限算子界，至少需要矩阵非负/守恒包络、同 K 的矩阵与财富误差、续值绝对界、质量传播区间及能在该区间内证明合法性不变的 guard；终端 `g` 也必须有适用的误差界。

一般连续时间/观测算子、完整合法动作的统计支持与候选外界、隐藏路径首次越界/清算风险，以及真实账户经济表现仍不能由本批源码或定向检查推出。对应 Unknown 和 `ModelUnavailable` 等准入限制继续保留；新增风险不能由本批迁移自动获准。

本批没有新增 CI、策略模拟器、虚拟成交或真实资金学习；此文档没有目标 Linux 性能、完整真实 Shadow 或实盘经济验收的新证据。未验证项保持 `NotVerified`，总控不能仅凭 State/Release 版本升级或检查数量关闭完整交付。
