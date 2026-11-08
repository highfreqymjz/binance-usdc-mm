# Binance USDC 永续做市

唯一设计：[FINAL_SYSTEM_DESIGN.md](docs/FINAL_SYSTEM_DESIGN.md)。

当前已实现独立 Binance 协议基础、L2 离线回放、未决订单敞口参考状态、Hawkes 记忆与条件 CTMC 数值参考、合法整数数量穷举参考。完整实时交易系统仍在实施，CLI 不提供 live 下单入口。

首次构建：`cargo test --locked --workspace`（需下载依赖）。依赖缓存就绪后可加 `--offline`。

协作入口：[CONTRIBUTING.md](CONTRIBUTING.md)。

回放：cargo run --offline -p binance-mm -- replay --symbol TESTUSDC --snapshot examples/snapshot.json --deltas examples/depth.ndjson --units examples/units.json。

[实施状态](docs/IMPLEMENTATION_STATUS.md)列出所有未完成项。旧交易所代码、配置和数据已移出活动项目；没有旧 live 二进制或依赖。

离线生命周期与恢复：

```sh
cargo run --offline -p binance-mm -- scenario --config examples/lifecycle-config.json --events examples/lifecycle.ndjson --journal /tmp/binance-new-run.wal --max-record-bytes 65536
cargo run --offline -p binance-mm -- recover --journal /tmp/binance-new-run.wal --max-record-bytes 65536
```

日志路径必须不存在，防止覆盖证据。示例资金/限额仅为合成测试数据，不是策略金额档位或实盘授权。上述命令不发送网络请求。当前构建仍不是完整生产系统。

公共行情采集与校验回放：

```sh
cargo run --locked -p binance-mm -- capture --config examples/capture.json --output /tmp/binance-public-new.wal
cargo run --locked -p binance-mm -- replay-capture --journal /tmp/binance-public-new.wal --max-record-bytes 16777216
```

`capture` 仅使用公开行情接口；日志不提交到仓库。采集配置中的资源与时间参数是工程示例。账户对账、生产执行与完整联合模型仍未完成。

私有消息离线回放：

```sh
cargo run --locked -p binance-mm -- replay-private --config examples/private-config.json --frames examples/private-frames.ndjson --journal /tmp/binance-private-new.wal --max-record-bytes 65536
```

示例刻意包含未登记的订单，预期得到 `orphan:external-example` 恢复问题；不得将它解释为可恢复交易。资金相关历史字段名带 `product_atoms`，设置 `accounting` 时统一使用其声明的 `money_scale`；无此字段的旧合成场景仍使用价格与数量的乘积单位。

离线继续恢复原日志：

```sh
cargo run --locked --bin binance-mm -- resume --journal /path/to/state.wal --events /path/to/recovery-events.ndjson --max-record-bytes 1048576
```

恢复先取得独占写锁并校验整个日志，持久记录重启边界。已尝试命令保留 UNKNOWN，新增风险锁存；可继续合并离线事实和记录取消。损坏尾部拒绝恢复且不截断。此入口没有真实账户对账或网络发送能力。

工程底座修订与审查：[FOUNDATION_REVIEW_AND_PLAN.md](docs/FOUNDATION_REVIEW_AND_PLAN.md)。当前采集写 schema 2，独立校验 Depth/Trade/Ticker/Mark，保留 q/nq 和真实字段时间语义；旧 schema 1 回放保持旧的 depth 验证范围。新采集要求显式 recorder/bootstrap 字节预算、公共去重容量及 Book 容量，示例值是待压测的工程配置，不是服务器能力结论。

已封口采集的冷归档（需要安装 Zstandard CLI，路径通过 `--zstd` 指定）：

```sh
cargo run --locked --bin binance-mm -- archive-capture --source /tmp/binance-public-new.wal --archive /tmp/binance-public-new.wal.zst --manifest /tmp/binance-public-new.manifest.json --zstd zstd --max-record-bytes 16777216
cargo run --locked --bin binance-mm -- verify-archive --archive /tmp/binance-public-new.wal.zst --manifest /tmp/binance-public-new.manifest.json --zstd zstd
```

压缩只处理无活动写者且回放封口有效的日志，执行压缩与全量解压哈希核验，生成带内容哈希的 manifest；拒绝覆盖已有输出，原始日志始终保留。云端上传、无缝分段与删除策略尚未实现。归档测试调用本机 `zstd`；Linux 测试环境须先安装该程序。
