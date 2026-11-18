# 验收状态与证据索引

本轮核对的文档基线：`4bbe65c0482a`（2026-11-18）。本次未执行生产验证，不能据此宣称系统完成或可启用 Real。对[八项关闭表](CERTIFIED_QVI_IMPLEMENTATION_ROADMAP.md)尚未提交同一冻结版本的完整证据包。下列历史事实不外推至该版本。

## 1. 证据分级与统一关闭规则

- **CodeMerged**：GitHub main 存在源码；**不表示数学证明或真实运行通过**。
- **ProvenUnderAssumptions**：定理前提、原 K/策略/数据域、证明和外推边界逐项可核；某假设未证仍为 Unknown。
- **NumericallyCertified**：有向外区间、浮点/终端/生成元/尾部误差、状态与动作域身份；点估计或网格收敛实验不是严格证书。
- **StatisticallySupported**：真实时间外行动条件数据、删失与参数不确定性支持域；公共 Hawkes log-score 不能证明自己的被动 Fill 盈利。
- **LinuxMeasured**：与提交/配置/Release 完全一致的原始目标机数据；旧 SSH 能连接或旧 Recorder P99 不算新完整 Shadow。
- **NotVerified**：尚无对应版本的验证证据。**Unknown**：需要的计算或证明缺失；另记是否落在承诺的支持域内。已知域外、权限被拒和有证经济等待分栏记录，不一律写成 Unknown。上述情况均不取消对已有风险的合法保护职责。

所有 #54、#55、#56、#58、#91、#96、#107–#112 保持 OPEN，直到其真实 DoD 与最终设计 §16 的整体验收均达到。不得依赖合并 PR、文档或 GitHub Issue 本身授予账户/资金/真实交易权限。用户需要另外批准账户、产品、动作、资本/最大损失、绝对 T、退出 g、保护操作并遵守交易所许可。

## 2. 历史证据（只读，不复写为当前 PASS）

历史实现、版本、源统计和目标机诊断按其原 SHA 留在 [docs/evidence/](evidence/) 下；[2026-11-15 集成审查](INTEGRATION_REVIEW_20261115.md) 也是历史快照，[2026-11-16 联合通知记录](JOINT_NOTIFICATION_IMPLEMENTATION.md) 属于当时模型语义说明。**这些文件不得当作最新 main 的编译、数学或实盘合格证。**

- [历史 Linux 只读核查](evidence/2026-11-16-linux-live-readonly-followup.md) / [目标机审计](evidence/2026-11-16-target-audit.md)
- [旧版发行验证](evidence/2026-11-16-linux-release-check.md) / [原始数值检查](evidence/2026-11-16-implementation-checks.md)
- [有限首达与清理记录](evidence/2026-11-17-first-arrival-and-legacy-cleanup.md)

新的实际结果应由 Owner 建立**另一个带提交 SHA 和运行时刻的证据记录**并更新本页，不改写既有事件证据。

[此前逐项源码/Schema 复核及其各自基线（历史快照，不是当前排期或 PASS）](https://github.com/highfreqymjz/binance-usdc-mm/blob/4bbe65c0482af955cb0f8eb6b52c514d6b29a696/docs/IMPLEMENTATION_STATUS.md)。
