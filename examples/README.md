# 示例配置：只用于理解当前源码，不能作为 Real 配置

唯一目标是[FINAL_SYSTEM_DESIGN.md](../docs/FINAL_SYSTEM_DESIGN.md)定义的两个 crate 和 Shadow/Real 两模式。本文只说明**当前仓库仍存在的示例文件**，不为它们追加新的运行模式、虚拟收益或长期兼容承诺。真正运行条件见[操作手册](../docs/OPERATIONS.md)。

## 文件用途和清理裁决

| 文件 | 当前用途 | 最终处理 |
|---|---|---|
| `binance-shadow.json` | `mm-mkconfig.py` 的模板：唯一 Shadow，无私有/发送权限；缺模型报告 `ModelUnavailable` | 已合并进唯一 Shadow |
| `binance-service.json` | 公开服务与 schema 演示，含合成数字和关闭的交易能力 | **移除重复内容**；不得变为真实资金模板 |
| `binance-connection.json` | Binance 连接/协议入口样例 | 仅保留真正用于唯一 Connector 的配置字段 |
| `binance-demo-execution.json` | 合成 demo 应急/配置夹具，**不代表受权 Real** | 完成真实产品/账户能力与保护配置后清理 |
| `control-status-request.json` | 只读控制消息示例 | 可保留并由唯一运维入口提供 |

`observed-local-model.json`、`fit-observed-local.json`、`finite-belief.json`、`observable-smdp.json`、`account-economics-synthetic.json` 已删除；上表其余行是现存文件及后续清理目标。真实市场模型须使用 Shadow 的真实可观测来源、实际证据与支持域；只有获授权发送的 Real 订单能产生自身 Fill/删失/后续价格证据。**同一模型合同 M 下的 b(Z,Θ) 随真实观察即时更新，不逐笔重发已认证 V^M(t,X,b,r)**；非热模型语义/覆盖域变更才需要相容价值/旧单后验迁移与受控原子发布。不能从模板取虚拟费率、延迟或自有 Fill。

## Binance 权威输入优先

实际账户/合约/交易对信息必须来自官方 API：`exchangeInfo`（规则/TIF/过滤器/限额）、`commissionRate`（本账户真实 Maker/Taker）、Account/Position/SymbolConfig/LeverageBracket（仓位和保证金）、Open Orders/User Trades/Income（自有订单/费用与 Funding）、Depth WS+REST、aggTrade、mark/index/reference、其他可用的低频流。每项有来源/时间/有效期及明确缺失处置；不能将本文件中任何 `tick`、`stepSize`、`min_notional`、`fee` 或余额数值复制为动态生产常量。

RiskMandate（绝对授权期限 T、终端撤单与清算 g、Post-only Maker 边界、方向/持仓期限、资本/尾损/识别预算等）是人为声明，ModelRelease（联合参数后验与净财富继续价值）是经过真实证据验证、原子发布的不可变**单个版本**；运行中可受控发布一致新版本；它们不是由 Binance API 自动赋予的资金授权。

## 当前只读入口

```sh
cargo build --locked --release -p exchange-connectors
target/release/exchange-connectors --venue binance --environment live --symbol BTCUSDC query instruments
target/release/exchange-connectors --venue binance --environment live --symbol BTCUSDC shadow --config <mm-mkconfig 生成的 config.json>
```

`BTCUSDC` 只是命令示例。`shadow` 无 `model_release_file` 时只读采集并报告 `ModelUnavailable`；有 SHA 绑定的完整 ModelRelease 才记录 no-send 候选，当前并无可证明已校准完整的发布包。任何示例配置不因拥有合法 JSON schema 或能编译就取得真实交易许可。

## 风险与停止

真实 Real 启动和任何真实订单均须用户单独批准账户、symbol、操作、资金/敞口、最大可接受损失、退出政策，并先核验实际 Maker 零费率、dead-man、独立 watchdog、WAL/UNKNOWN、可取消的所有订单类型和保证金。`stop_file`、SIGTERM、HTTP Cancel All 都**不能单独证明已无活动订单**；必须以交易所真实活动单、成交和仓位对账判定 Clean/Unclean。没有完整实现时不通过手动修改示例字段绕过风险门。

## 对维护者

以后不在这里维护几百行陈旧阈值和模拟命令；源码字段与协议必须读最新实际代码和 Binance 文档。修改配置 schema 时同步最终设计（如涉及经济/权限）、操作手册和当前实施状态。清理旧 JSON 之前核对实际调用者；不删恢复仍引用的真实记录、订单身份和关键账户证据。
