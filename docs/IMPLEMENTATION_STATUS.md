# 验收状态与证据索引

本轮核对的文档基线：`4bbe65c0482a`（2026-11-18）。本次未执行生产验证，不能据此宣称系统完成或可启用 Real。对[八项关闭表](CERTIFIED_QVI_IMPLEMENTATION_ROADMAP.md)尚未提交同一冻结版本的完整证据包。下列历史事实不外推至该版本。

## 3. 证据分级与统一关闭规则

- **CodeMerged**：GitHub main 存在源码；**不表示数学证明或真实运行通过**。
- **ProvenUnderAssumptions**：定理前提、原 K/策略/数据域、证明和外推边界逐项可核；某假设未证仍为 Unknown。
- **NumericallyCertified**：有向外区间、浮点/终端/生成元/尾部误差、状态与动作域身份；点估计或网格收敛实验不是严格证书。
- **StatisticallySupported**：真实时间外行动条件数据、删失与参数不确定性支持域；公共 Hawkes log-score 不能证明自己的被动 Fill 盈利。
- **LinuxMeasured**：与提交/配置/Release 完全一致的原始目标机数据；旧 SSH 能连接或旧 Recorder P99 不算新完整 Shadow。
- **NotVerified/Unknown**：未测、没证明、域外、权限/账户未到位。未知阻止普通新增风险但不取消既有风险保护职责。

所有 #54、#55、#56、#58、#91、#96、#107–#112 保持 OPEN，直到其真实 DoD 与最终设计 §16 的整体验收均达到。不得依赖合并 PR、文档或 GitHub Issue 本身授予账户/资金/真实交易权限。用户需要另外批准账户、产品、动作、资本/最大损失、绝对 T、退出 g、保护操作并遵守交易所许可。

## 4. 历史证据（只读，不复写为当前 PASS）

历史实现、版本、源统计和目标机诊断按其原 SHA 留在 [docs/evidence/](evidence/) 下；[2026-11-15 集成审查](INTEGRATION_REVIEW_20261115.md) 也是历史快照，[2026-11-16 联合通知记录](JOINT_NOTIFICATION_IMPLEMENTATION.md) 属于当时模型语义说明。**这些文件不得当作最新 main 的编译、数学或实盘合格证。**

- [历史 Linux 只读核查](evidence/2026-11-16-linux-live-readonly-followup.md) / [目标机审计](evidence/2026-11-16-target-audit.md)
- [旧版发行验证](evidence/2026-11-16-linux-release-check.md) / [原始数值检查](evidence/2026-11-16-implementation-checks.md)
- [有限首达与清理记录](evidence/2026-11-17-first-arrival-and-legacy-cleanup.md)

新的实际结果应由 Owner 建立**另一个带提交 SHA 和运行时刻的证据记录**并更新本页，不改写既有事件证据。

[此前逐项源码/Schema 复核及其各自基线（历史快照，不是当前排期或 PASS）](https://github.com/highfreqymjz/binance-usdc-mm/blob/4bbe65c0482af955cb0f8eb6b52c514d6b29a696/docs/IMPLEMENTATION_STATUS.md)。

## #91 代码路径收敛（2026-11-18/19，分支 `cleanup/91-single-online-joint-path`）

按 #mm-status 的清理审计执行，不保留兼容路径：

| 项 | 结果 | 证据状态 |
|---|---|---|
| 默认构建 | 默认、no-default、offline-tools、`exchange-offline`、`--workspace --tests` 五种配置 `cargo check` 无错误、无警告 | 本机 cargo check；未运行测试 |
| 唯一在线 Joint 路径 | `JointRuntime.rooted_window` 必填；Alpha continuation（求解器、文件、安装缓存、尾部求解）删除 | 同上 |
| Dense | `ValueRepresentation`、dense 值/受限值/门控值/far-horizon、网格求解器、发布误差估计删除；`ArtifactData.joint` 必填；非联合证据路径（`ContinuousEvidence`、`Frame.continuous`、`InformationModel`）删除 | 同上 |
| 研究代码 | 未被消费的 stationary first-arrival 只在测试构建；被拒绝的 continuation bound 推导和未接线的 held-flow closure 用带理由的 `#[expect(dead_code)]` 保留，一旦接线构建即报错提醒 | 同上 |
| 旧市场模型与重复统计出口 | 全仓库无非测试引用的旧项已删（清单见该提交说明）；安全/恢复/待接线数学项保留 | 引用关系由脚本核对 |
| 热路径 | 每帧重复的模型律校验、点模型克隆、事件全表扫描、目录重建改为每实例一次 | 东京 WAL 本地重放：每帧约 4.5 ms 降到约 0.65 ms（之后又去掉一次目录重建，未单独重测） |
| 后验表示（#96） | 条件高斯坐标、保矩合并、未通知公开事件的泊松测度（MATHEMATICAL_ACCEPTANCE §19） | ProvenUnderAssumptions，待 #56；近似项为 Unknown |

相对 main 净减约 1.2 万行。旧 release JSON 与旧 Core WAL 不再兼容，需重新生成。
