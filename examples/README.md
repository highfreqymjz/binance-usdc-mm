# 示例配置：只用于理解当前源码，不能作为 Real 配置

唯一目标是[FINAL_SYSTEM_DESIGN.md](../docs/FINAL_SYSTEM_DESIGN.md)定义的两个 crate 和 Shadow/Real 两模式。本文只说明**当前仓库仍存在的示例文件**，不为它们追加新的运行模式、虚拟收益或长期兼容承诺。真正运行条件见[操作手册](../docs/OPERATIONS.md)。

## 文件用途和清理裁决

| 文件 | 当前用途 | 最终处理 |
|---|---|---|
| `binance-shadow.json` | 无私有/发送权限的公开只读采集脚手架；旧 `serve` 只得到 Recorder | **合并**进唯一 Shadow；缺模型报告 `ModelUnavailable` |
| `binance-service.json` | 公开服务与 schema 演示，含合成数字和关闭的交易能力 | **移除重复内容**；不得变为真实资金模板 |
| `binance-connection.json` | Binance 连接/协议入口样例 | 仅保留真正用于唯一 Connector 的配置字段 |
| `binance-demo-execution.json` | 合成 demo 应急/配置夹具，**不代表受权 Real** | 完成真实产品/账户能力与保护配置后清理 |
| `control-status-request.json` | 只读控制消息示例 | 可保留并由唯一运维入口提供 |
| `observed-local-model.json`、`fit-observed-local.json` | 无真实校准数据的模型示例 | **删除**；不能充当生产 Release |
| `finite-belief.json`、`observable-smdp.json` | 独立数值参考/Oracle 示例 | **删除**；不作为产品验收依据 |
| `account-economics-synthetic.json` | 合成经济输入 | **删除**；经济报告只能基于真实账户账务 |

**这些文件当前仍实际存在**，上表写的是后续清理目标；本轮是文档合同更新，不能声称对应 Rust/JSON 已删除。真实模型须在 Shadow 非热预热中使用真实观察、明确来源与支持域，构建经审核的 ModelRelease；生产 Real 不自动拟合、不读取合成费率/延迟/成交假设。

## Binance 权威输入优先

实际账户/合约/交易对信息必须来自官方 API：`exchangeInfo`（规则/TIF/过滤器/限额）、`commissionRate`（本账户真实 Maker/Taker）、Account/Position/SymbolConfig/LeverageBracket（仓位和保证金）、Open Orders/User Trades/Income（自有订单/费用与 Funding）、Depth WS+REST、aggTrade、mark/index/reference、其他可用的低频流。每项有来源/时间/有效期及明确缺失处置；不能将本文件中任何 `tick`、`stepSize`、`min_notional`、`fee` 或余额数值复制为动态生产常量。

RiskMandate（允许的资本、损失、退出等）是人为声明，ModelRelease（统计与继续价值）是经过证据验证的冻结结果；它们不是由 Binance API 自动赋予的资金授权。

## 当前只读入口

```sh
cargo build --locked --release -p exchange-connectors
target/release/exchange-connectors --venue binance --environment live --symbol BTCUSDC query instruments
target/release/exchange-connectors --venue binance --environment live --symbol BTCUSDC serve --config examples/binance-service.json
```

`BTCUSDC` 只是命令示例。`serve` 使用只读示例时只是 Recorder；`shadow` 要求 SHA 绑定的有效完整 ModelRelease，当前并无可证明已校准完整的发布包。任何示例配置不因拥有合法 JSON schema 或能编译就取得真实交易许可。

## 风险与停止

真实 Real 启动和任何真实订单均须用户单独批准账户、symbol、操作、资金/敞口、最大可接受损失、退出政策，并先核验实际 Maker 零费率、dead-man、独立 watchdog、WAL/UNKNOWN、可取消的所有订单类型和保证金。`stop_file`、SIGTERM、HTTP Cancel All 都**不能单独证明已无活动订单**；必须以交易所真实活动单、成交和仓位对账判定 Clean/Unclean。没有完整实现时不通过手动修改示例字段绕过风险门。

## 对维护者

以后不在这里维护几百行陈旧阈值和模拟命令；源码字段与协议必须读最新实际代码和 Binance 文档。修改配置 schema 时同步最终设计（如涉及经济/权限）、操作手册和当前实施状态。清理旧 JSON 之前核对实际调用者；不删恢复仍引用的真实记录、订单身份和关键账户证据。
