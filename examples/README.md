# 示例配置：只用于理解当前源码，不能作为 Real 配置

唯一目标是[FINAL_SYSTEM_DESIGN.md](../docs/FINAL_SYSTEM_DESIGN.md)定义的两个 crate 和 Shadow/Real 两模式。本文只说明**当前仓库仍存在的示例文件**，不为它们追加新的运行模式、虚拟收益或长期兼容承诺。真正运行条件见[操作手册](../docs/OPERATIONS.md)。

## 示例文件用途

| 文件 | 当前用途 |
|---|---|
| `binance-shadow.json` | 唯一运行配置生成器模板，必须用真实官方规则生成；缺合格模型为 `ModelUnavailable` |
| `control-status-request.json` | 控制协议的 status 请求样例；Shadow 不开放控制 socket |
| `binance-real.env.example` | 凭据环境变量名称说明，不包含授权或密钥 |

固定输入保存在 `tests/fixtures/`，不能作为运行配置。真实市场模型须使用 Shadow 的真实可观测来源、实际证据与支持域；自身执行证据须来自可核验的真实自身订单记录（包括获授权使用的历史记录），不能从未发送的 Proposal 推断。**同一模型合同 M 下的 b(Z,Θ) 随真实观察即时更新，不逐笔重发已认证 V^M(t,X,b,r)**；非热模型语义/覆盖域变更才需要相容价值/旧单后验迁移与受控原子发布。不能从模板取虚拟费率、延迟或自有 Fill。

## Binance 权威输入优先

实际账户/合约/交易对信息必须来自官方 API：`exchangeInfo`（规则/TIF/过滤器/限额）、`commissionRate`（本账户真实 Maker/Taker）、Account/Position/SymbolConfig/LeverageBracket（仓位和保证金）、Open Orders/User Trades/Income（自有订单/费用与 Funding）、Depth WS+REST、aggTrade、mark/index/reference、其他可用的低频流。每项有来源/时间/有效期及明确缺失处置；不能将本文件中任何 `tick`、`stepSize`、`min_notional`、`fee` 或余额数值复制为动态生产常量。

RiskMandate（绝对授权期限 T、终端撤单与清算 g、Post-only Maker 边界、方向/持仓期限、资本/尾损/识别预算等）是人为声明，ModelRelease（联合参数后验与净财富继续价值）是经过真实证据验证、原子发布的不可变**单个版本**；运行中可受控发布一致新版本；它们不是由 Binance API 自动赋予的资金授权。

## 当前只读入口

```sh
cargo build --locked --release -p exchange-connectors
target/release/exchange-connectors --venue binance --environment live --symbol BTCUSDC query instruments
target/release/exchange-connectors --venue binance --environment live --symbol BTCUSDC shadow --config /absolute/path/to/config.json
```

`BTCUSDC` 只是命令示例。`shadow` 无 `model_release_file` 时只读采集并报告 `ModelUnavailable`；有 SHA 绑定的完整 ModelRelease 才记录 no-send 候选，完整验收须另附同版本证据。任何示例配置不因拥有合法 JSON schema 或能编译就取得真实交易许可。

## 风险与停止

真实 Real 启动和任何真实订单均须用户单独批准账户、symbol、操作、资金/敞口、最大可接受损失、退出政策，并先核验实际 Maker 零费率、dead-man、独立 watchdog、WAL/UNKNOWN、可取消的所有订单类型和保证金。`stop_file`、SIGTERM、HTTP Cancel All 都**不能单独证明已无活动订单**；必须以交易所真实活动单、成交和仓位对账判定 Clean/Unclean。没有完整实现时不通过手动修改示例字段绕过风险门。

## 对维护者

源码字段与协议必须读最新实际代码和 Binance 文档。修改配置 schema 时同步最终设计（如涉及经济/权限）、操作手册和当前实施状态。清理旧 JSON 之前核对实际调用者；不删恢复仍引用的真实记录、订单身份和关键账户证据。
