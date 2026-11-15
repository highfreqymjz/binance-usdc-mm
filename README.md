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

**当前 `Cargo.toml` 仍含 `crates/mm-sim`，并非已经完成两个 crate 的迁移。** 现有 `exchange-connectors serve` 使用公开配置时仅是 Recorder（录制/事实处理），不是完整 QVI Shadow。另有 `shadow` CLI，要求合格、经 SHA 绑定的 ModelRelease 才能进行完整候选诊断；当前未证实存在已校准完整的联合发布包。目标服务器上的实际 Maker 资格、执行恢复/撤单、模型后验和经济有效性也尚未完成端到端验收。

旧 `mm-sim`、`mm-sim-replay`、离线 Oracle、重复采集/部署与旧模拟夹具都是 §17 规定的**待清理过渡物**，不再是允许的最终架构。已经存在的订单 WAL/恢复读取、真实私有事实和风控禁止随之删除。当前状态详见[实施状态](docs/IMPLEMENTATION_STATUS.md)。

## 当前只读示例（仅用于理解接口）

```sh
cargo build --locked --release -p exchange-connectors
target/release/exchange-connectors --venue binance --environment live --symbol BTCUSDC query instruments
target/release/exchange-connectors --venue binance --environment live --symbol BTCUSDC serve --config examples/binance-service.json
```

`BTCUSDC` 仅是示例；`examples/` 配置包含合成值、默认关闭交易能力，不能改个开关就作真实订单配置。真正的 Shadow/Real 部署、动态 API 初始化、模型准入和停止恢复必须按最终设计实现并在真实目标环境验收。
