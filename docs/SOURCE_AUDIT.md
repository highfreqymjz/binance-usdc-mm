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
