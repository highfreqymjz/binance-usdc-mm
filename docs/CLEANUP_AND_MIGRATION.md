# 源码迁移与清理边界

按 [#411](https://github.com/highfreqymjz/binance-usdc-mm/issues/411) 和[最终设计](FINAL_SYSTEM_DESIGN.md)交接。每次列出旧入口、真实消费者、接管入口、持久格式和需保留的责任。生产退出与恢复兼容分别验收。

| 退出生产的职责 | 接管与验证 |
|---|---|
| 独立 Learner、第二 Core、跨进程发布、常规 WAL 学习轮询、Identification、Shadow、Demo | Trader 消费 Core 已提交的内存增量，执行反馈进入候选评分，Watchdog 独立保护。检查命令、服务、配置、脚本及部署引用；内部函数名按实际消费者判断。 |
| 历史成交格资格、固定窗口/样本数、强制探针 | 公共结构与同条件私有校正在合法动作上估值。保留覆盖、删失、不确定性、真实时限和冷启动信息。 |
| 全域 QVI、绝对价值区间普通排序、逐 lot / 双侧重复路径 | 点复核核、相对库存价值、剩余订单增量及条件经济矩接管。逐项核验排序和部分成交。保护所需物理上界继续保留。 |
| 双重解析、重复订单簿、重复应用和持久化、诊断热路径 | 唯一 Core 提交、有界后台、可靠写入与发送屏障；验证费用不漏记、成交不重复、日志积压可回落。 |
| 旧资本策略字段与风险倍率 | 按 [#410](https://github.com/highfreqymjz/binance-usdc-mm/issues/410) 批准和同效用切换后删除失效消费者，传承已用额度及未结负债。 |

## 交接顺序

1. 切换前停止新增风险，记录源/目标发布、授权、发送者、已持仓、订单代际、在途义务、待入账费用、请求预留、学习参数和标签水位。
2. 用同一事实切面交接 Core/学习检查点，校验序号、链哈希和必要 WAL 后缀；缺少可验证迁移时保留原证据，向交易所按身份核账。
3. 核对恢复后的账本、发送围栏、待成熟反馈及模型消费者，再按所有消费者可恢复的水位回收。增量覆盖中断须明确记录。
4. 源码、脚本、配置、现行文档与恢复格式一并核验。[#408](https://github.com/highfreqymjz/binance-usdc-mm/issues/408) 按相同实际版本记录证据。[旧版记录](https://github.com/highfreqymjz/binance-usdc-mm/blob/2abe1eca74b6d9f15c234cbac46cb8f8e6db6ccf/docs/CLEANUP_AND_MIGRATION.md)保存按版本交接的旧格式说明。

[Execution.tla](../verification/tla/Execution.tla) 保留为独立的发送安全规约。它描述 WAL 持久化前后的发送许可和 watchdog 接管，部署服务无运行依赖，TLC 结果仍待取证。
