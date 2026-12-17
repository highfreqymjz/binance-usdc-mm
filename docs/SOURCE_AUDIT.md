# 生产源码审计索引

| 事项 | 所有者与核查入口 |
|---|---|
| #406 生产链 | [调用链](CALL_PATHS.md) 与 [实施状态](IMPLEMENTATION_STATUS.md) |
| #407 数学和选择 | [数学规范](FINAL_SYSTEM_DESIGN.md)、[估值审计](QUOTE_VALUATION_AUDIT.md)、control/surface.rs 与 control/decide.rs |
| #408 真实账户、恢复与生产证据 | engine.rs、journal.rs、[操作手册](OPERATIONS.md)。保留真实账本和未决命令 |
| #409 条件学习与资源 | control/condition.rs、control/inventory.rs、model_lifecycle/learner/private_calibration.rs，见[实现合同](QUOTE_IMPLEMENTATION.md) |
| #410 资本 | control/reward.rs、State::control_inputs_for_model、State::check_live_plan 及发送时账户复验 |
| #411 退役与隔离 | control/publication.rs 绑定当前参数和时钟，snapshot.rs 与 engine.rs 校验代际。旧报价生成器、局部续算、递归估值与行情实验入口均不参与生产 |

本索引记录本次源码核查范围。首次线上运行与恢复证据见实施状态，真实收益未验收。

## 后续逐项审计

[公式、模型参数与统计口径](DEEP_AUDIT.md) 记录新的计算合并、派生字段、学习恢复变化和未确认项。[文件清单](DEEP_AUDIT_FILES.tsv) 独立列出本轮修改范围。

## 前一轮静态清理

[逐文件行数](STATIC_CLEANUP_FILES.tsv) 覆盖 crates 下的 Rust 文件，包括构建脚本和测试源码。开始时 172 个文件、108300 行，记录时 172 个文件、107862 行，净变化 -438 行。两个切面均含未提交文件，差异包括并行修改，无法全部归因于本轮。

[计算合并、接口删除与遗留事项](LEARNING_AUDIT.md) 补充[生产调用链](CALL_PATHS.md)。本轮未编译、未运行测试、未测量性能。下方早期验收结果仅适用于对应快照。

并行版本按零交易手续费建模，见[操作手册](OPERATIONS.md)。原有费率身份核对与执行手续费预留已移除。实际扣费入账和缺费门禁仍有独立职责，不能证明下单前预留充分。非零费率条件下资金覆盖未确认。

## 交易流水线的复用边界

| 环节 | 计算或读取时机 | 失效条件与检查 |
|---|---|---|
| 会话身份 | 启动将经核验的适配器指纹绑定到 Session | 每帧与引擎指纹及合约直接比较。合约不一致即拒绝 |
| Maker / Taker | 每次启动首次成功核验签名响应。后续完整核账引用同一响应摘要 | 未得到有效响应不得视为核验成功。进程运行中不探测远端调档，费率变更须更新绑定并重启。实际佣金按成交事实入账 |
| 规则和账户 | 每次调度只判断一次是否需要读取规则。每份配置和限额响应到达时检查一次 | 规则失效、权限、杠杆、交易锁和账户变更仍须检查。先到的仓位等待同轮账户应答 |
| 队列 | 当前订单同价自有量在本次观测内计算一次，同价改单共用深度 | 价格或观测改变后重新取数 |
| 订单和恢复 | 订单按单行解码，完整核账复用历史订单做补查与提交 | 查询仅用创建时间确定入簿，直接未成交新单回执可用其生效更新时间。身份冲突拒绝，不重发未知命令 |

首次安装生成配置与 Trader 启动是两个独立的身份核验边界。保护接管仍预留一次启动查询的请求成本。以上为源码审计结论，未测量实际请求次数和耗时。

## 2026-12-16 早期配对快照（历史记录）

以本地 main 26d4f163 和并行工作区为基础。在 target 下用 Git 归档加工作区差异生成只用于编译的配对快照，没有创建分支或 Git 工作树。两侧均包括同一版 decide、surface 和 watchdog。后续并行的 ledger、decide、surface、refill 变化不计入清理收益。没有部署、连接账户或测试真实交易。

[文件清单](CLEANUP_FILES.tsv) 按两侧物理行数统计，覆盖 166 个原文件和 42 个新增 Rust 文件。role 是文件主用途，1 为生产或构建，2 为恢复和兼容，3 为验证，7 为待逐项判断。混合文件包括内联测试。4 重复、5 未使用、6 已退役仅在有证据时标到具体行为，未认定整份文件可删除。清单不含本次审计说明自身。Rust 130 → 172 文件，108,664 → 108,916 行，净增 252 行。未达到缩量目标。

| 入口 | 原行数 | 现行数 | 子模块职责 |
|---|---:|---:|---|
| engine | 13131 | 5368 | State 的 221 个方法按交易责任分组，收据和模型安装独立处理 |
| daemon | 3329 | 2521 | 配置、输入、决策日志 |
| driver | 2450 | 1433 | 周期、派发、保护、事件调度 |
| session | 2481 | 1704 | 决策和私有证据 |
| operating_metrics | 3239 | 1806 | 输入、账务、报价、决策和输出 |
| runlog | 2090 | 1707 | 写入线程与维护 |

### 行为和调用链

- 4 自有深度。active_orders → own_displayed_index → display_bounds_for_order。上下界共用同一笔订单及未确认改单价格，已确认无挂起命令时复用上界。改单后价格可能变化时仍分别计算上下界。无报价资格或证据不足时保持原拒绝路径。
- 4 恢复。auto_recovery 的 account_cursors 直接排除 private/history 和 private/transport，删除仅用于先采集再删除的 private_cursors。Journal 与 Checkpoint 共用目录定位、同步和错误转换。保留写入、同步、重命名及目录同步的顺序。
- 5 RecordReader::verify_successor 在仓库内没有调用，已删。外部调用者需核对该公开 API 变化。FrameLink、逐帧哈希和序列校验仍用于实际读取。没有改变线格式。
- 4 统计。note_inputs、note_effects 采集后由 reporting 的 status 和 close_window 输出。RunLog 的有序分位点共享桶扫描。同一窗口阶段的四个分位点和日志中的三个重复分位点共用结果。不同直方图独立扫描。保留外部可见字段及序列化名称。
- Session::observe_model → submit_cut → State::control_inputs_for_model → apply_decision。Driver::tick_with_ingress 负责调度，prepared_sibling 验证同一决策的两腿，start_dispatch 保留各自的发送检查。State::apply_scoped 分派 apply_receipt 和 apply_model_install。决策检查与发送前检查可能看见不同订单和账户状态，未跨时点缓存。详见[调用链](CALL_PATHS.md)。
- service 的两处 PendingRead 字段构造相同。REST 线程提交和 WS 派发的失败路径不同，抽出七项参数转发不减少实际工作。保留两处构造。

### 计算对照

本机 Apple Silicon，rustc 1.99.1 -O，直接提取两版 Histogram 方法。依次加入 i × 7919 mod 10000000 纳秒，i 为 0 到 4095，每次加入后核对 500、950、990、999 千分位，4096 组一致。固定最后的直方图，每轮查询十万组，交替五轮，旧实现中位数 69.690 ms，新实现 18.149 ms。编译并行运行，结果只描述此微基准，不推断交易吞吐。最大扫描由四次 496 桶降到一次，未增加历史存储或计算预算。

### 未完成项

[学习审计](LEARNING_AUDIT.md) 列出候选复用、FIFO、历史淘汰和参数消费者。配对快照按 build.rs 算出的 MM_LEARNING_ID 均为 8ea5c08b4f6d60c1d1dbbe20586117198b1098fdb59f2373b6d11c6b30b1c5a3。此相等仅覆盖清理差异。并行估值变化已经改变实际工作区身份。未取得可用于离线恢复的历史学习样本，未放宽读取条件。

此阶段保留的接口已有后续清理，见文首更新。

### 验收范围

配对快照的原有 127 项断言测试全部通过，清理侧另有 3 项覆盖直方图、双腿成交与撤单超时、未知改单责任。只对比了相同测试的断言结果，没有逐字段比较完整交易轨迹。离线 WAL 小样本仅验证四条字符串记录跨版本读取，不覆盖真实账户或学习恢复。早期工作区 Linux Release 构建完成，期间工作区持续变化，产物不可用作当前代码的验收依据。

并行修改还涉及 engine 子模块、模型生命周期、费用、执行和估值。在配对快照之外纠正了 QueueMass 实现块的位置和保证金局部 Result 的类型标注。最后一次工作区检查遇到并行费用接口变更产生的编译错误。按用户更新停止后续编译及测试。最新工作区编译状态未知。
