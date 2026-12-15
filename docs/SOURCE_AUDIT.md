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

## 交易流水线的复用边界

| 环节 | 计算或读取时机 | 失效条件与检查 |
|---|---|---|
| 会话身份 | 启动将经核验的适配器指纹绑定到 Session | 每帧与引擎指纹及合约直接比较。合约不一致即拒绝 |
| Maker / Taker | 每次启动首次成功核验签名响应。后续完整核账引用同一响应摘要 | 未得到有效响应不得视为核验成功。进程运行中不探测远端调档，费率变更须更新绑定并重启。实际佣金按成交事实入账 |
| 规则和账户 | 每次调度只判断一次是否需要读取规则。每份配置和限额响应到达时检查一次 | 规则失效、权限、杠杆、交易锁和账户变更仍须检查。先到的仓位等待同轮账户应答 |
| 队列 | 当前订单同价自有量在本次观测内计算一次，同价改单共用深度 | 价格或观测改变后重新取数 |
| 订单和恢复 | 订单按单行解码，完整核账复用历史订单做补查与提交 | 查询仅用创建时间确定入簿，直接未成交新单回执可用其生效更新时间。身份冲突拒绝，不重发未知命令 |

首次安装生成配置与 Trader 启动是两个独立的身份核验边界。保护接管仍预留一次启动查询的请求成本。以上为源码审计结论，未测量实际请求次数和耗时。
