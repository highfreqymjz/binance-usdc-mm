# Binance 连接与离线适配指南

更新：2026-11-13。唯一部署范围是 Binance 单个 USDC 永续交易对；Kraken 仅用于离线合同与公开参考研究。当前源码缺口见 [实施状态](IMPLEMENTATION_STATUS.md)，目标见 [最终设计](FINAL_SYSTEM_DESIGN.md)。

## 公开只读

```sh
cargo run -p exchange-connectors -- --venue binance --environment live --symbol BTCUSDC query instruments
cargo run -p exchange-connectors -- --venue binance --environment live --symbol BTCUSDC capture --seconds 5 --output /tmp/binance-book.ndjson
cargo run -p exchange-connectors -- --venue binance --symbol BTCUSDC serve --config examples/binance-service.json
```

BTCUSDC 是命令示例。最终交易对必须根据 Binance 真实录制数据选择并冻结。公开模式不加载凭据。检入的 service/shadow 配置使用合成规则、关闭交易能力，不能直接用于实盘。

## 账户与执行边界

Binance 凭据使用 `BINANCE_API_KEY` / `BINANCE_API_SECRET`，通过环境提供，不写入配置、Git 或日志。账户只读与执行需要对应授权，不由公开连接推定。

`execution::Binding` 绑定环境、账户、产品、精确单位、规则和部署身份；ProtocolBinding 的完整生产迁移尚未结束。Session、Driver 与执行仍有内置 Venue 分支，不能据 registry 存在就宣称第三协议可直接投产。

查询账户、持仓、活动订单和历史是恢复的不同证据；HTTP ACK 不替代账户终态。发送结果不明保留 UNKNOWN，不自动重发变更。恢复与普通请求共用持久准入和实际请求成本预算。

## 服务配置

`daemon::ConfigFile` 拒绝未知字段，结构以 `crates/exchange-connectors/src/daemon.rs` 为准。

| 配置 | 语义 |
|---|---|
| `binding` / `core` | 一致的市场、单位、规则、风险及请求预算 |
| `core_wal` / `evidence_wal` | 独立路径，事实与原始证据持久化 |
| `stop_file` | 请求停止；是否干净退出以实际撤单、仓位和核账结果为准 |
| `queue_capacity` / `maximum_record_bytes` | 有界队列和单记录容量 |
| `private` | 私有 worker；公开示例为 false |
| `execution` | 可选执行 Driver；应急模式不具有正常报价权限 |
| `control_socket` | 可选本地 owner 接口，不能替代正式发布和执行许可 |
| `model_release` | 固定、版本化的模型发布包，需身份、支持域、时限和误差证据 |

`examples/binance-demo-execution.json` 是合成 demo 应急示例，`emergency_only=true`，不代表真实账户或完整报价配置。Kraken 示例只保留作离线适配输入，不进入部署包。

## 离线工具

- `replay`、`wal-verify`、`wal-checkpoint`、`evidence-report`：证据回放与状态检查。
- `export-training`：经生产 Session/内核导出公开训练数据；不能重建未记录的 apply 时间、私有决策流和 timer tick。
- `calibrate-release`：通过冻结 Plan/Program 和数据拟合、构建发布输入；不能从事实类别或特征轴凭空生成隐藏过程与执行模型。
- `markout-estimate`、`paired-baseline`：离线参考和对照；真实后续公开行情不能证明自有成交。
- `core-model`、`core-kernel`、`account-economics`、`mm-sim`：无账户网络权限的离线工具。

命令选项以 `crates/exchange-connectors/src/main.rs` 为准。使用说明见 [examples](../examples/README.md)，公开部署见 [deploy](../deploy/README.md)，启动恢复见 [运行手册](OPERATIONS.md)。本轮未验证任何实网或账户路径。
