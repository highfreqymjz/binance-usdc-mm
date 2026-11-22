# 示例配置：只用于理解当前源码，不能作为 Real 配置

使用示例时把市场事实、账户证据和运行目的分开填写。公共 Shadow 可检查后验与 QVI 决策，行动统计和库存周期收益需来自对应账户的实际尝试与核账。

唯一目标是[FINAL_SYSTEM_DESIGN.md](../docs/FINAL_SYSTEM_DESIGN.md)定义的两个 crate 和 Shadow/Real 两模式。本文只说明**当前仓库仍存在的示例文件**，不为它们追加新的运行模式、虚拟收益或长期兼容承诺。真正运行条件见[操作手册](../docs/OPERATIONS.md)。

## 文件用途和清理裁决

| 文件 | 当前用途 |
|---|---|
| `binance-shadow.json` | 唯一运行配置生成器模板，必须用真实官方规则生成。模板本身既没有 `model_lifecycle` 也没有模型发布：照它生成的实例**永远只采集**，启动日志写 `ModelUnavailable … public read-only collection, no candidates`，不会预热，也不会有候选 |
| `model-lifecycle.json` | `mm-mkconfig.py --lifecycle` 的策略文件：模型结构和声明的先验。数量域、库存上限、亏损预算和时钟不在其中，由生成器从 `core.mandate` 和两个显式时刻推出；里面的队列前方量、命令延迟、回执与拒绝速率、失败退出分支、状态转移速率上界和各项容量都是**声明值**，不是测量结果。`reduce` 为 null：没有自身订单证据时不提供减仓动作 |
| `control-status-request.json` | 唯一运维入口的只读控制请求 |
| `binance-real.env.example` | 凭据环境变量名称说明，不包含授权或密钥 |

旧 service、demo-execution 和 connection 配置入口已删除，不保留旧路径兼容。运行时所需配置必须由 `deploy/bin/mm-mkconfig.py` 根据官方响应和操作者显式政策生成，不得使用测试夹具或合成账户数据。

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

`BTCUSDC` 只是命令示例。`shadow` 既无 `model_release_file` 也无 `model_lifecycle` 时只读采集并报告 `ModelUnavailable`：行情在收、WAL 在写、进程健康都不说明它会建模，排障先看实际加载的配置和这条启动日志。配置 `model_lifecycle`（[操作手册](../docs/OPERATIONS.md) 3a）后服务才自己预热、建模并安装；有 SHA 绑定的完整 ModelRelease 才记录 no-send 候选，当前并无可证明已校准完整的发布包。任何示例配置不因拥有合法 JSON schema 或能编译就取得真实交易许可。

## 风险与停止

真实 Real 启动和任何真实订单均须用户单独批准账户、symbol、操作、资金/敞口、最大可接受损失、退出政策，并先核验实际 Maker 和 Taker 有符号费率与合同一致、dead-man、独立 watchdog、WAL/UNKNOWN、可取消的所有订单类型和保证金。`stop_file`、SIGTERM、HTTP Cancel All 都**不能单独证明已无活动订单**；必须以交易所真实活动单、成交和仓位对账判定 Clean/Unclean。没有完整实现时不通过手动修改示例字段绕过风险门。

## 对维护者

以后不在这里维护几百行陈旧阈值和模拟命令；源码字段与协议必须读最新实际代码和 Binance 文档。修改配置 schema 时同步最终设计（如涉及经济/权限）、操作手册和当前实施状态。清理旧 JSON 之前核对实际调用者；不删恢复仍引用的真实记录、订单身份和关键账户证据。
