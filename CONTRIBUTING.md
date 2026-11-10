# 项目协作

详细协作、认领与阶段验收流程见 [COLLABORATION.md](docs/COLLABORATION.md)。

唯一设计基准为 `docs/FINAL_SYSTEM_DESIGN.md`；真实完成情况见 `docs/IMPLEMENTATION_STATUS.md`，验证记录见 `docs/VALIDATION_LOG.md`。先阅读这三份文档，再认领实现范围。

新增开发约束：先读 FINAL_SYSTEM_DESIGN 第 2.1–2.2 节；优先实现与验证 Kraken，Binance 在线验收等待连通恢复。两所必须调用同一内核，协议和校准参数独立；不得复制第二套策略。现有旧交易所实现不直接恢复，按当前合同实现适配。

## 工作方式

- 每项改动使用独立分支，经 Pull Request 讨论、验证后合并至 `main`。说明解决的问题、涉及的设计条款、测试结果与剩余限制。
- 在开始修改共享模块前明确文件范围与接口；不要覆盖其他贡献者尚未合并的工作。
- 模型、单位或状态机变更必须同步设计与实施状态；参考算子、合成测试和实盘验证须明确区分。
- 不提交账户凭据、私钥、真实账户日志或原始行情采集文件。不恢复已移除的旧交易所实现。
- 本仓库当前没有完整实盘入口。新增实盘路径必须落实设计要求的对账、持久化意图、未知订单敞口和风险检查。

## 验证

```sh
cargo fmt --all -- --check
cargo clippy --locked --workspace --all-targets -- -D warnings
cargo test --locked --workspace
```

网络测试仅启动本机 TLS/WebSocket 服务，需要允许回环端口监听；测试不需要交易所密钥、不发送订单。公共接口采集属于单独的集成检查，不把本机测试通过描述成真实交易验证。
