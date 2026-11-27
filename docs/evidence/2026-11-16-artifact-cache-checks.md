# Artifact 可变借用与派生缓存核验

> 历史归档。下文保留当时的版本、命令与实测结果。当前目标见[最终设计](../FINAL_SYSTEM_DESIGN.md)，实现进度以[实现状态](../IMPLEMENTATION_STATUS.md)为准。

> 证据索引（2026-11-20）。模型版本切换及缓存失效，可用于核查冻结预测和可重放身份。 下文的日期、SHA 和运行结果按原记录解释。[当前实施状态](../IMPLEMENTATION_STATUS.md)

基于已推送 `5047844`。对应最终设计 §7.6、§12.5、§15.6、§19.3。同一Artifact的模型、价值、资格与索引身份不得脱节。

## 修复

原 Artifact 公开模型字段与三项 OnceLock；原地修改或 clone 后修改可以保留旧 identity、传播模型或风险资格。JointContinuation 内的 index 随其 clone 复制，插入另一个父模型后可能携带旧验证状态。

Artifact 现为透明序列化包装，wire字段在 ArtifactData 中；四项派生缓存全部私有。任意可变字段借用经 DerefMut，先清 identity/propagation/qualified/joint_index。索引移到真正决定其语义的父Artifact；JointContinuation只含wire数据。alpha::validate仅接收父Artifact并从中取得runtime，不能用另一父runtime填入缓存。Engine状态仍Arc共享，不增加每事件整模型复制。

序列化字段、顺序和严格未知字段校验保持；State23/Release10不因纯缓存所有权修改升级，不增加兼容解码。

## 实际核验

- `cargo test -p mm-core --lib runtime_invariants --locked --offline`：19/19，包括共享/独占 Arc::make_mut、跨父continuation插入、新Post后资格由true变false、身份与当前wire hash一致、传播模型重算与反序列化清缓存。
- `cargo test -p mm-core --lib wire_tests --locked --offline`：6/6，包括State23 checkpoint完整解码/编码/digest与Arc共享身份。
- `cargo check --workspace --all-targets --features offline-tools --locked --offline`：PASS（主体封装与调用迁移后）。
- `cargo check -p exchange-connectors --bin exchange-connectors --no-default-features --locked --offline`：PASS，无警告。构建专用Prepared/Tail项按实际feature限定，未添加allow(dead_code)。
- 独立只读审查未发现绕过invalidate路径；/private/tmp外部crate访问data/四cache实际均E0616，预期exit101。日志 `/private/tmp/mm-artifact-privacy-probe.log`。

这项修复不产生连续状态、统计、路径风险或一般G_g证书，不改变新增风险资格硬门，不能据此关闭总控Issue。
