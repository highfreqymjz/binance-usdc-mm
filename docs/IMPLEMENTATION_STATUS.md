# SOLUSDC 实施与验证

## 生产流水线与证据分级

基线 82a5b35d。目标见 [最终规范](FINAL_SYSTEM_DESIGN.md)，生产资格 NotVerified。此前的故障记录留在 [Git 历史](https://github.com/highfreqymjz/binance-usdc-mm/blob/82a5b35d/docs/IMPLEMENTATION_STATUS.md)，包括约 830 秒全局 OOM 与接管失败。不得将旧运行冒充新版本结果。

验收按实际运行 SHA、二进制、配置、模型与 WAL 水位关联。依次检查输入与额度、账户与保护、预测与队列、库存续值、同切面候选价值、Desired、Attempt、Effect、成交、补单及成熟反馈。区分未知、未覆盖、非法、过期、跨零和已证非正。单独核验活跃内存、积压、接管、费后经营和容量。测试不代替真实经营证据。
