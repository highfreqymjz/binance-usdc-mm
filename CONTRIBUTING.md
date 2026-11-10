# 项目协作

详细协作、认领与阶段验收流程见 [COLLABORATION.md](docs/COLLABORATION.md)。

唯一设计基准为 `docs/FINAL_SYSTEM_DESIGN.md`；真实完成情况见 `docs/IMPLEMENTATION_STATUS.md`，验证记录见 `docs/VALIDATION_LOG.md`。先阅读这三份文档，再认领实现范围。

开发前阅读 FINAL_SYSTEM_DESIGN 第 2.1–2.3、15–17 节，以及 [本地任务管理](docs/AGENT_COORDINATION.md)。Kraken 优先验证；Kraken 和 Binance 都是必需实现，Binance 环境不可达时单列线上待验收。新增交易所复用同一连接合同和内核，协议及校准参数独立，不复制策略或在核心添加交易所协议分支。

## 工作方式

- 每项改动使用独立分支，经 Pull Request 讨论、验证后合并至 `main`。说明解决的问题、涉及的设计条款、测试结果与剩余限制。
- 在开始修改共享模块前明确文件范围与接口；不要覆盖其他贡献者尚未合并的工作。
- 模型、单位或状态机变更必须同步设计与实施状态；参考算子、合成测试和实盘验证须明确区分。
- 不提交账户凭据、私钥、真实账户日志或原始行情采集文件。不恢复已移除的旧交易所实现。
- 仓库已有 `serve`、可选执行 driver、恢复及 watchdog 路径，完整生产闭环尚未验收；不得从入口存在推断可自主实盘。实现必须落实对账、持久化意图、UNKNOWN 敞口和风险检查。

## 验证

```sh
cargo fmt --all -- --check
cargo clippy --locked --workspace --all-targets -- -D warnings
cargo test --locked --workspace
```

网络测试仅启动本机 TLS/WebSocket 服务，需要允许回环端口监听；测试不需要交易所密钥、不发送订单。公共接口采集属于单独的集成检查，不把本机测试通过描述成真实交易验证。
