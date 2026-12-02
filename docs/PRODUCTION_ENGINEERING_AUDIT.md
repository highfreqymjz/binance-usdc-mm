# 生产工程审计（当前合同）

历史审计已固定保留于[修订前版本](https://github.com/highfreqymjz/binance-usdc-mm/blob/602eaac4d4ca781d3ccdc05b99d561e25af8f493/docs/PRODUCTION_ENGINEERING_AUDIT.md)，包括旧 Shadow/Learner 的采样及 2026-11-30 记录，只用于版本追溯，不是生产要求、当前性能或部署证明。

当前工程合同以 [FINAL_SYSTEM_DESIGN K0–K9](FINAL_SYSTEM_DESIGN.md) 为准。#409 负责下列生产热点，#411 负责接管删除，#408 用同版实际资源、延迟和经营结果验收。最新审阅基线 602eaac4；本次未执行目标机 benchmark。

| 消费者 | 必须实现/核对的计算边界 |
|---|---|
| 权威事实 | 单次 typed decode、源身份/epoch/序号、Book/Ledger/Orders/Commands 唯一提交；每条真实事件只更新一次，缺口局部重同步 |
| 快路径 | 当前 cut 与依赖驱动更新，缓存条件响应和价格行共享尾部，精确库存边际，先 Keep/Cancel/可行空侧，不先枚举全价量或重复每 Q 求核；不等待库存全表 |
| 后台 | 同一 Trader 内增量 score/信息、参数和参考 b/U；有界合并求解请求、真实观测不丢、不可变快照发布，CPU/steal/实际内存分别测量 |
| 持久化 | 只在权威路径落盘，发送前 durable Attempt；组提交不改变事件语义，严禁跳过 fsync/必要写入来缩短延迟；按真实分段测量 |
| 状态身份 | 用已验证版本与增量身份避免反复全量 JSON/hash/Book clone；保持确定性恢复、签名/围栏一致 |
| 私有回报 | 按真实代际和 tradeId 去重；迟到费用、终态、在途义务继续存在至核清；校准只消费一次成熟观测 |
| 资源及日志 | 日志编码/诊断离开热路径，日志轮转与丢弃可查；真实账务/WAL 不因诊断预算丢失；不长时间运行占核 profiler；主机积分/steal、RSS/峰值、积压和保护余量均核对 |
| 回收 | 检查点与必要 WAL 后缀能恢复权威账本、未决、参数与标签。保留迟到事实身份、单调 ID、水位和关账证据；无验证不删；历史不参与普通热路径扫描 |
| 经营 | P99完整决策目标≤5ms，分别记录实际时延与覆盖、空档及补单；发单量、计算成功、正模型分数均不代替实际净财富 |

真实运行身份及开放项只在 [IMPLEMENTATION_STATUS](IMPLEMENTATION_STATUS.md) 和 #485 更新；[运维](OPERATIONS.md) 和 [部署](../deploy/README.md) 保留真实协议、恢复、只读入口。不得在此另立生产模型、学习框架或授权。