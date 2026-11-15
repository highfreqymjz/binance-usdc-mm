# Legacy market-census（待合并后删除）

本目录是旧的 Binance 公开行情独立录制/重建工具，**不是最终系统的第三条数据流、运行模式或模型校准服务**。最终架构要求真实行情只能通过 `exchange-connectors` 的唯一接入和 `mm-core` 的 Canonical Facts/联合观测进入 Shadow/Real，见 [最终设计](../../docs/FINAL_SYSTEM_DESIGN.md) §2、§9、§17。

当前目录仍可能有历史真实记录的读取、数据缺口诊断等有用功能；代码清理前先核对实际调用者与可替换的 Connector 接入，防止丢失证据和真实统计标注。随后删除重复 Python 采集器、旧 `l2book` Replay/离线报表及此 README，不创建一个新的持久数据平台。**本页不再建议启动第二个常驻采集进程**，也不把公开 L2 推断为自有队列/订单成交或策略盈利。

原始历史样本的来源证明如仍被真实数据校准所引用，应在唯一证据链中迁移/存档，不能简单删掉尚未核销的样本。当前交付差距见 [实施状态](../../docs/IMPLEMENTATION_STATUS.md)，任务由 [总控 #107](https://github.com/highfreqymjz/binance-usdc-mm/issues/107) 管理。
