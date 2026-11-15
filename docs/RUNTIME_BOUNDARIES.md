# 当前运行边界记录（仅迁移用，将随旧安装器删除）

**此文件不再是设计规范，不再定义第三个离线/Replay/模拟架构。** 唯一最终目标见 [FINAL_SYSTEM_DESIGN.md](FINAL_SYSTEM_DESIGN.md) §1、§14、§17；实际尚未完成的迁移见 [IMPLEMENTATION_STATUS.md](IMPLEMENTATION_STATUS.md)。本文件暂时保留，仅因为当前 `deploy/bin/mm-install.sh` 仍复制 `RUNTIME_BOUNDARIES.md`；在精简安装器时应连同其引用一起**删除此文件**，不允许长久维护第二份架构地图。

## 当前源码（尚未迁移）

| 当前入口或源码 | 现在实际用途 | 最终裁决 |
|---|---|---|
| `exchange-connectors serve` | 使用只读配置时，是真实公开 Recorder，**不是**完整 QVI Shadow | 合并至唯一 Shadow；无合格模型显示 `ModelUnavailable` |
| `exchange-connectors shadow` | 要求哈希校验 ModelRelease 的无发送候选/观测 | 保留决策语义；并入唯一 Shadow launcher/unit |
| `exchange-connectors watchdog/query/control` | 应急和运维辅助入口 | 只保留真实 Core/账户/保护必需能力，不是策略模式 |
| `mm-core` | 单一订单簿、联合模型、QVI、订单 FSM、WAL/风险、账本 | 唯一生产内核 |
| `exchange-connectors` | Binance 网络/协议/账户/发送与主程序 | 唯一交易所接线层 |
| `mm-sim` / `mm-sim-replay` / `account-economics` | 旧独立数据导出、拟合、数值与账户分析 | 删除 crate；必要真实数据/Release 构建并入 Shadow 非热预热或 Core/Connector 辅助工具 |
| `exchange-offline`、`core-model`、`core-kernel` | 旧独立模型构建/诊断、WAL 工具 | 只保留唯一正式构建/真实恢复所必需的部分；删除冗余 CLI |
| `venue_double`、历史 Replay、Oracle、模拟测试和研究脚本 | 旧虚拟/数值验收工具 | 按 §17 清理；不创建替代环境，不删除生产真实恢复 |
| `tools/market-census` | 额外的真实公开数据采集/质检 Python 工具 | 与 Connector 的唯一录制/证据通道去重；完成后删除重复目录 |

## 必须避免的迁移错误

- **当前存在，不等于最终允许**：`Cargo.toml` 仍有三个 crate；当前旧二进制能 build 也不是未来产品验收。
- **旧函数含有生产价值时先迁移，再删除包**：因果原始证据、冻结发布身份、真正的 WAL/订单恢复、账户费用及交易所保护仍必须存在。
- **禁止长久保留此表**：待安装器停止复制此文件，直接删除；后续统一以最终设计、实施状态和操作手册定位。
- **不改写历史事实**：旧文件/命令是否出现过可以在 Git 历史查询；不要为了清理把来源/权限/已知未知混作一个成功状态。
