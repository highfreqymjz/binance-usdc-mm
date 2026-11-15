# Binance USDC 永续做市系统

最终目标：**一个 `mm-core`、一个 `exchange-connectors`、Shadow Run 和 Real Run 两种模式**。首版只实现 Binance USDⓈ-M 单个 USDC 永续交易对。目标是同一联合模型在合法、风险及真实净经济约束内主动争取高成交量；不保证盈利。

**文档权威：**[最终设计](docs/FINAL_SYSTEM_DESIGN.md) → [当前实施状态](docs/IMPLEMENTATION_STATUS.md) → [运行手册](docs/OPERATIONS.md) → [部署说明](deploy/README.md) → [协作规则](AGENTS.md)。任务以[总控 #107](https://github.com/highfreqymjz/binance-usdc-mm/issues/107)为唯一主线。

## 最终架构

```text
Binance public/private/REST + real API fees, rules, budgets, account
        |
exchange-connectors: network, timestamps, protocol, true account evidence
        |
mm-core: canonical facts / book / QR-Hawkes / Bayesian / joint QVI
         joint adaptive layers: price, quantity, number, TTL, cancel/replace
         risk / wealth / WAL / orders FSM / latency / incidents
        |
        +-- Shadow Run: real evidence and no-send candidate decisions
        |
        +-- Real Run: separately authorized real orders -> private fills/ledger
                 + independent watchdog / deadman / cancel all / reconcile
```

### 必须遵守

1. **所有 Binance 能权威提供的动态事实都从真实 API 获取**，包括账户实际费率、合约过滤器、资金费、限额、真实资金/仓位和所有已知订单；数据有来源/有效期，不拿示例值补全未知项。
2. 统一 QVI 实时决定双方挂单的层数、每层价/量、计划寿命/复核点和管理动作；在有安全及保守净经济资格时积极追求真实成交量。无固定 TTL/spread fallback、RL、生产在线训练或自动模型晋级。
3. Shadow 必须技术上无下单能力；Real 必须用户单独批准资金、风险、交易产品、保护与退出政策，不能因模型通过而自动开单。
4. 发生卡死或关停时停止新增、触发交易所 deadman / watchdog / Cancel All / 核对订单，必要时经许可 reduceOnly。**撤单请求不是零活动订单确认，零挂单也不是零仓位**。
5. 普通全量 Debug 默认保留 60 秒并有容量上限；真实 WAL 和异常证据独立保留，逐阶段测量 Receive→Proposal/Send/ACK。首轮 P99.9 目标 5ms / 10ms，**尚未实测**。
6. 本地开发、兼容 Linux 环境构建不可变二进制、目标机 Shadow、独立授权 Real；不建立 CI、第二测试平台、策略 Replay、虚拟交易或假成交盈利框架。

## 当前代码与目标的区别

workspace 已只剩 `mm-core` 与 `exchange-connectors`；`mm-sim`、虚拟 venue、数值 Oracle、合成 fixture 和重复的 Python 采集已删除。运行模式是 `shadow` 与 `real`（别名 `serve`）：

- `shadow` 没有 `model_release_file` 时只读采集真实公开行情，runlog 和退出报告写 `ModelUnavailable`；有合格 Release 时记录 no-send QVI 候选。部署只有一个 `mm-shadow-run` / `mm-shadow@`。
- 模型发布步骤在离线二进制 `exchange-offline`（不含发送入口）：`export-training` → `calibrate-release` → `build-release` → `verify-release`。

**仍未完成**：从真实数据自动生成完整联合 Release 的标准链（目前需手写 `ReleaseBuild` 模板）、Real 的目标账户验收、60 秒滚动日志与 incident 报告、全链路延迟实测。详见[实施状态](docs/IMPLEMENTATION_STATUS.md)。

## 公开只读示例

```sh
cargo build --locked --release -p exchange-connectors
target/release/exchange-connectors --venue binance --environment live --symbol SOLUSDC query instruments
target/release/exchange-connectors --venue binance --environment live --symbol SOLUSDC shadow --config <mm-mkconfig 生成的 config.json>
```

配置由 `deploy/bin/mm-mkconfig.py` 从 Binance 实际 exchangeInfo 生成；`examples/` 中的配置含合成值、交易能力关闭，不能改个开关就作真实订单配置。
