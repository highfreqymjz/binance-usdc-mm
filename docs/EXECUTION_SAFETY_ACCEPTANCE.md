# 执行与故障验收清单

更新：2026-11-10。本文是 [最终设计](FINAL_SYSTEM_DESIGN.md) 第13、15–16节的验收清单，不定义独立架构，也不将清单勾选为已经通过。历史测试结果在 [验证日志](VALIDATION_LOG.md)，当前阻断项在 [实施状态](IMPLEMENTATION_STATUS.md)。#54 实现、#56 独立验证，#53 提供双所协议证据。

## 当前代码边界

共享生产内核位于 `crates/mm-core/src/`：engine/input/facts、orders/ledger/contracts/risk/safety、journal、request_budget/service、fencing/handoff/recovery。网络适配及生产调度位于 `crates/exchange-connectors/src/`：execution/service/broker、session/stream/driver/daemon、bootstrap/auto_recovery/watchdog。

旧 `legacy-regression` crate 的 DurableEngine、SendAttemptAt 等仅为旧合同回归对象，不是生产 API；它们通过不替代 mm-core 和当前 daemon 的验收。当前订单发送、服务请求和流连接分别经共享准入；所有路径都必须满足同一 durable-before-send、不确定结果保留和 fencing 不变量。

## 必需矩阵

| 对象 | 注入/反例 | 通过条件 |
|---|---|---|
| 公共行情 | 快照桥接、序列缺口/旧epoch、重复乱序、交叉/容量超限、单侧delta | 整批原子，完整coverage与BBO正确；失效后不报价，不能用ticker/mark补造L2 |
| 观测及时间 | 多事件同帧、越支持域、不同出队延迟、缓存冷热 | 原始receive保持不变，apply/send分别记录；事实不因模型失败丢失；模型锁存可追溯 |
| 私有与账务 | 快照/增量竞态、迟到费用、重复/冲突成交、陌生订单、现金冲突、溢出 | 成交数量先入账，费用未知保留；去重稳定；原子失败，不假造零仓位/零钱 |
| 命令状态 | 旧代际ACK、拒绝改单/撤单、取消期间成交、部分发送、ACK前崩溃 | 事实轴/命令轴分离，UNKNOWN保留全可达敞口，不按目标重发，不误释放原单 |
| 双所协议 | 不支持能力、参数/签名错误、HTTP2xx内业务拒绝、429/418/451/5xx、响应超限 | 对照官方manifest逐项分类；能力不降级，明确拒绝与UNKNOWN区分，不规避限制 |
| 请求预算 | 真实共享作用域、窗口跨界、token补充、保护额度、未知扣费、重启 | 连接/查询/续期/变更统一付费；UNKNOWN不退款；保护优先；独占bootstrap假设可证明 |
| 发送门 | WAL前/后失效、准备到写入过期、fencing term改变、重复代际 | 无持久证据不发送；最终期限/权限重检；旧owner不可再次发变更 |
| 恢复 | 活动单早于history窗口、页数/保留不足、前后账户变化、流重叠缺口 | 独立活动订单+历史/现金/成交覆盖，查询非原子时锁存；not-found不当作未成交 |
| 调度 | 持续行情、慢REST、队列满、私有成交与续期并发 | 单写者不阻塞网络等待；保护/租约/超时有截止服务；丢帧不能静默继续 |
| deadman | 续期UNKNOWN/旧代际/延迟ACK/超时/重启/关闭值 | 不把未确认当有效保护；到期不推定仓位退出或额度释放，继续对账 |
| 风险与模型 | 任意命令前缀、路径内强平、缺费率、未知误差、过期模型/mark | 同一硬风险门；未知不填零；应急不依赖策略预测，新增风险保持锁定 |
| WAL与磁盘 | 短写/fsync失败、撕裂尾/篡改、锁冲突、磁盘满 | 不返回伪durable ACK；拒绝不合法续写；正常新增停止，应急独立存储按预验收路径执行 |
| 独立watchdog | primary挂起/复活、旧lease、复制期间租约变化、应急存储失败 | 新term先fence；有界复制独立WAL；只Cancel/Reduce；主/应急不双报价 |
| 停机与退出 | stop、信号、剩单、部分退出/dust、断网、未知方向 | 停新增、撤单/查询、可确认仓位reduceOnly、最后核账；未解决报unclean和残余风险 |
| 发布与运维 | 错规则/账户/模型、坏配置、错误权限、升级/回滚不兼容 | 启动前拒绝；不重放历史动作；证据/检查点可恢复；密钥不入日志/Git |

故障矩阵须覆盖 Kraken/Binance 两适配器和第三合成适配器；算法/模拟测试、loopback网络、独立进程与真实交易所分别列结果。真实账户实验需要明确授权，不能由工程任务推定。

## 验收记录格式

每项记录：设计条款、源码SHA、适配器/环境/账户模式、输入fixture及hash、注入点、命令、预期不变量、实际结果、残余风险、审核者。状态使用未开始/实现中/待审核/实测待验收/验收通过，不把“库内测试曾覆盖类似对象”当成生产矩阵通过。

必须运行 fmt、locked all-target clippy、完整 workspace tests、MSRV、rustdoc、release/CLI smoke；依赖变更另审audit。跳过的loopback、缺失独立审核、地区限制和缺账户授权逐项保留。具体历史通过数不作为本清单现行通过数。
