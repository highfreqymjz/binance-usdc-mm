# 真实来源训练证据与 Core 学习记录重算

> 历史归档。下文保留当时的版本、命令与实测结果。当前目标见[最终设计](../FINAL_SYSTEM_DESIGN.md)，实现进度以[实现状态](../IMPLEMENTATION_STATUS.md)为准。

> 证据索引（2026-11-20）。Core 学习记录和原始来源，供历史校准按水位重算。 下文的日期、SHA 和运行结果按原记录解释。[当前实施状态](../IMPLEMENTATION_STATUS.md)

基线 `52e28a9`。对应最终设计 §3、§7.3、§9、§14.3、§15.5；生产统计与经济资格仍 Unknown。

## 长期报告的实际重算

唯一 `learning-report` 入口使用配置中的真实 Core WAL 和长期归档。先以有界流式读取确定归档截止和内容 SHA，再通过现有 `Engine::inspect_history` 执行原 Core 事件及安装的联合过滤路径，逐项比较 `learning::records`。真实分数和后验由原模型执行产生，不能仅凭归档自身 checksum 或字段 hash 通过。

重算限定在归档截止以内，最终核对该截止的 WAL chain hash、账户/产品及货币单位。报告摘要再次读取的归档 SHA 必须相同。修复了“非预测记录可藏在截止之后，但仍以较早截止 hash 通过”的实际边界漏洞。空批次和重复批次不制造样本；没有实际预测评分时明确 `joint_prediction_recomputation_verified=false`。

完整当前格式 Core 历史必须保留；旧 State15、缺段或撕尾不能用当前检查点补充成已验证的过去。当前 inspect_history 仍读取截止之后的整条源 WAL，因此其后发生不完整写入也可能使报告拒绝；不会把不完整状态报告为成功。不新增独立策略 Replay/Oracle。

## 训练 dataset v3

真实 Session tap 保留原 Canonical Frame。每包携带 source/run/epoch/sequence、receive/apply/wall/正确交易所时间语义、typed public provenance、覆盖游标、本包观测掩码与 canonical 单位。掩码为 false 的字段必须为 None；旧 Mark/BBO 不在私人消息或其他源更新时重复计作测量。已有共同 Mark 轴时，QuoteEdge 不重复观察同一 Mark。

原始 JSON 按 hash 内容寻址保存并限制单包/总体容量；原始字面小数不被浮点格式覆盖。raw_sha 与规范化 payload_sha 分别核对。只有 canonical frame 时明确原始编码不可得。已提交但不用于训练的 metadata/query 消息记录排除原因；未进入 Core 的拒绝/重复包不伪称训练样本。

每段初始状态分为原模型先验及其 `prior_time`、当时已知的 canonical 快照与逐轴来源引用、首包实际新观测。需要模型 prior 的评分拒绝 `prior_time != start`；不把 seed 平移到新分段时间。直接公共市场拟合可读保留的历史 receipts，但不能借此声称联合后验重建。

Builder v10 使用有来源的起始盘口协变量，并仅在 Mark/BBO 本次实际更新时计算最近收到值之差。其拟合对象为异步已知信息坐标；同时物理价格、共同协方差和连续观察测度仍未识别。源到达/测量 law 尚需真正实现与实际数据资格，v3 的证据保真不能替代这些证明。

旧 dataset v2、缺少 required receipt/audit/prior 字段、来源/时间/掩码/hash 不一致直接拒绝，无兼容补值。State23/Release10/Joint law3 在本批保持。

## 验证范围

本批按固定输入 Core/协议/账务不变量核验，无真实订单、无 CI。定向结果：`learning_report::tests` 8/8、`source_evidence_checks` 1/1、`timestamp_tests` 4/4、`recovery_continuity_tests` 8/8、`observation_contract_tests` 2/2 全部通过。Session 检查覆盖新增的查询/排除原因保留断言。由于随后并行迁移已开始，总控用 HEAD `52e28a9` 加本批确切文件的隔离源码快照复核 workspace all-targets/no-default；不把下一批未提交迁移算入本批证据。当前没有包含真实预测样本的完整当前格式生产 WAL，因此真实预测重算正例和目标 Linux 新数据导出仍 NotVerified。四项核心最终目标及 §16 仍未闭合，不关闭 #107/#96/#110/#111。

隔离快照最终检查通过：`cargo check --workspace --all-targets --features offline-tools --locked --offline`、`cargo check -p exchange-connectors --bin exchange-connectors --no-default-features --locked --offline`、`cargo fmt --all -- --check`；工作树 `git diff --check` 通过。先前错误使用不存在的 bin 名 mm-binance，已改为实际 bin 重跑成功，不将错误命令算通过。
