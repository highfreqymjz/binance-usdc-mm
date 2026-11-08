# Binance 实施验证记录

旧 Kraken 测试记录随旧源码归档到 /private/tmp/binance-migration-legacy-20261107，不能作为 Binance 验收。

## 2026-11-07：初始实现

新增测试覆盖快照桥接等号、重复与缺口锁存、消息原子性、连接 epoch、未知改单互斥敞口、取消未知预留、成交 ID 去重、CTMC 解析解与误差预算、Hawkes 衰减与稳定性条件、动态整数尺寸和非凹搜索、精确小数及 HTTP UNKNOWN 分类。

整个交易系统仍未完成；这些测试不涉及账户、真实资金或盈利验证。

迁移后 cargo test --offline --workspace 全部通过：10 项合同/数值测试。独立 replay CLI 成功应用快照桥接增量，last_update_id=11，best_bid=[99,12]、best_ask=[101,10]。Cargo.toml、Cargo.lock 和活动 crates 已检查无 engine-core、kraken-protocol、trading-app 依赖。测试仅用合成数据。

## 2026-11-07：持久状态与账务闭环

新增经济等价账本、数量/费用分阶段去重、精确资金事件、带版本及 SHA-256 链的 WAL、独占文件锁、发送尝试持久化、未决重建、规则版本拒绝、风险委托校验、加权 ES、保证金分段算子、条件队列过滤、共同似然变点过滤、普通私有执行解码与基础 LIMIT 过滤器。

累计 25 项测试。新增用例覆盖日志截断/篡改、i128 往返、不可覆盖已有日志、迟到费用、恢复保留 UnknownPlace、重复发送拒绝、超预算改单原子回滚、旧规则拒绝、概率尾部、排队服务量不足、条件成交证据和极小似然。测试中发现并修复内部标记枚举的 i128 反序列化问题，以及有符号服务量差产生负成交的问题。

实际 scenario/recover CLI 在合成数据上结果一致：position=20，cash_product_atoms=997997，原订单 total=50、filled=20、pending=UnknownCancel。无网络、无真实账户。尚未验证生产联合模型、真实钱包/保证金、线上恢复或盈利。
