# 2026-11-23 东京主机：完整生命周期（Hawkes → 联合后验 → QVI）首次运行

> 历史归档。下文保留当时的版本、命令与实测结果。当前目标见[最终设计](../FINAL_SYSTEM_DESIGN.md)，实现进度以[实现状态](../IMPLEMENTATION_STATUS.md)为准。

范围：用当时已退役的 20 USDC 研究配置（#277）在不发单 Shadow 中运行完整模型生命周期。不含账户、密钥、订单；`transport_enabled=false`、`send_authorized=false`。该配置只用于历史实验，已从交付树移除。

## 输入

- 官方规则：`fapi/v1/exchangeInfo`（sha256 `e102300253dc173ec3b34a56c8862748308758c7cc561d97a0c21206adc7554f`），BTCUSDC：tick 0.1，最小数量 0.001，最小名义 50 USDC，价格带 ±5%。
- 范围：资金 20 USDC、受保护 0、最大亏损 10 USDC（暂定）、最大持仓 1 手；费率声明 Maker 2 bp / Taker 5 bp；T = 1795419900000000000（07:45 UTC，早于 08:00 的资金费结算）。
- Reduce 律：声明的先验（`docs/evidence/2026-11-23-declared-reduce-prior.md`，sha256 `fbcb97aa…1ea7`），无自身订单样本。
- `mm-mkconfig.py --lifecycle` 接受；服务预检 `validated=true`、`model_lifecycle_configured=true`、`transport_enabled=false`。

## 经过

| 实例 | 发布 | 结果 | 处理 |
|---|---|---|---|
| shadow-g | f03fc6a5 | 82 087 条记录时首次构建失败：`reduce template can cross confirmed inventory` | #278：构建器把内核拒绝的减仓组合当作「本状态没有这个动作」，与已有的满槽位、超库存同样处理 |
| shadow-h | ba083712 | 减仓错误消失；构建超过 5 分钟，Trader 固定 300 秒等待到期：`learner candidate deadline elapsed`；随后构建子进程在 1400 MB 上限处被 OOM，`OOMPolicy=stop` 连带停掉学习器 | #279：`builder_seconds` 策略项（研究配置 3600）；#280：学习器单元 `OOMPolicy=continue` |
| shadow-i | bf233eb5 | 学习器上限 1450 MB、不限速：两次构建分别在约 3.5、5 分钟时被 OOM（子进程常驻约 1.07 GB）；加 4 GB 交换文件后第三次构建在约 4.5 分钟时被 OOM：常驻 1.39 GB、虚拟 5.29 GB、已用交换 0.5 GB | 停止；交换文件已撤掉 |

各实例 Trader 均干净停止、0 failures（shadow-g 215 930 条，shadow-h 277 677 条，shadow-i 523 994 条）；学习器被 OOM 时 Trader 不受影响。shadow-i 在交换空间压力下最大入口滞后升到 2.69 s（其余实例约 0.9–1.1 s）。

## 结论

- **代码路径已打通到构建**：完整模型在真实行情上预热、拟合、进入 Release 构建，途中两个接通问题已修。
- **未通过：容量**。在 2 vCPU / 1.9 GiB 主机上完整 Release 构建内存不够：学习器约 0.4–0.7 GB，构建子进程超过 1.4 GB 物理内存且仍在增长（虚拟内存 5.3 GB）。配置没有为主机缩小。需要至少 8 GiB 内存的主机（与 #mm-status 中的建议一致），才能看到 ModelReady → ObservedPrior → Active → QVI 决策。
- **未验证**：模型安装、QVI 决策、Proposal、P99.9、模型替换。Reduce 律仍是声明的先验，任何由它生成的 Release 都只是诊断性的。

## 同时观察到（shadow-f，公共学习器）

证据 WAL 归档已按 1 GiB 上限自动删除（第 1–3 段已删，归档 1 073 230 160 字节）；Core 归档 2 080 340 784 字节，接近 2 GiB 上限，删除尚未触发。
