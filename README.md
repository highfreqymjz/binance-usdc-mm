# Binance USDC 永续做市系统

最终目标：**一个 `mm-core`、一个 `exchange-connectors`、Shadow Run 和 Real Run 两种模式**。唯一目标产品为 Binance USDⓈ-M 独立单账户/USDC 永续交易对实例；全部能力**一次性交付，不设第一版/第二版**。在**固定绝对授权期限 T** 内以合法 Post-only/Maker 提供流动性承担新增风险，主动成交仅用于授权减险/清算；在方向/资金/尾损/学习预算约束下只优化**期望可清算净财富**，真实成交量仅为 KPI；不保证盈利。

**文档权威：**[最终设计](docs/FINAL_SYSTEM_DESIGN.md) → [当前实施状态](docs/IMPLEMENTATION_STATUS.md) → [运行手册](docs/OPERATIONS.md) → [部署说明](deploy/README.md) → [协作规则](AGENTS.md)。任务以[总控 #107](https://github.com/highfreqymjz/binance-usdc-mm/issues/107)为唯一主线。

## 最终架构

```text
Binance public/private/REST + real API fees, rules, budgets, account
        |
exchange-connectors: network, timestamps, protocol, true account evidence
        |
mm-core: complete observable L2 / QR-Hawkes / joint belief b(Z,Theta), resource r
         fixed authorized T + closeout g / one net-wealth Bellman-QVI
         joint adaptive layers: price, quantity, number, TTL, cancel/replace
         real own-order survival/partial fill learning -> immediate belief update under same M
         changed model/coverage/mandate -> qualified value + posterior migration + atomic release
         risk / executable wealth / WAL / orders FSM / latency / incidents
        |
        +-- Shadow Run: real evidence and no-send candidate decisions
        |
        +-- Real Run: separately authorized real orders -> private fills/ledger
                 + independent watchdog / deadman / cancel all / reconcile
```

### 必须遵守

1. **所有 Binance 能权威提供的动态事实都从真实 API 获取**，包括账户实际费率、合约过滤器、资金费、限额、真实资金/仓位和所有已知订单；数据有来源/有效期，不拿示例值补全未知项。
2. 唯一净财富 Semi-Markov Bellman/QVI 联合决定全部双侧层数/价/量、Keep/Cancel/Amend、库存和下一复核；成交量仅为 KPI。QR-Hawkes 保留为真实市场模型，未知执行 Z 与未知规律 Θ 使用联合信念，所有真实可得多档信息不能固定压成八维。真实自身订单（未成交删失/部分成交/费用/成熟价格）使同一 M 内后验即时更新，已认证 V^M 直接处理新信念；**模型语义/支持域/T-g/风险合同改变时**才重新确认相容继续价值、处理未决订单后验迁移并原子发布。候选内部最优与候选外 scope gap 分开报告，未知不等于全域最优。无固定 TTL/spread/单手降级或第二策略。
3. Shadow 必须技术上无下单能力；Real 必须用户单独批准资金、风险、交易产品、保护与退出政策，不能因模型通过而自动开单。
4. 发生卡死或关停时停止新增、触发交易所 deadman / watchdog / Cancel All / 核对订单，必要时经许可 reduceOnly。**撤单请求不是零活动订单确认，零挂单也不是零仓位**。
5. 普通全量 Debug 默认保留 60 秒并有容量上限；真实 WAL 和异常证据独立保留，逐阶段测量 Receive→Proposal/Send/ACK。完整系统 P99.9 目标 5ms / 10ms，**尚未实测**。
6. 本地开发、兼容 Linux 环境构建不可变二进制、目标机 Shadow、独立授权 Real；不建立 CI、第二测试平台、策略 Replay、虚拟交易或假成交盈利框架。

## 当前代码与目标的区别

workspace 已只剩 `mm-core` 与 `exchange-connectors`；`mm-sim`、虚拟 venue、数值 Oracle、合成 fixture 和重复的 Python 采集已删除。运行模式是 `shadow` 与 `real`：

- `shadow` 没有 `model_release_file` 时只读采集真实公开行情，runlog 和退出报告写 `ModelUnavailable`；有合格 Release 时记录 no-send QVI 候选。部署只有一个 `mm-shadow-run` / `mm-shadow@`。
- 模型发布步骤在离线二进制 `exchange-offline`（不含发送入口）：公共市场链为 `export-training`；真实自身订单链为只读 `export-action-evidence`；二者由 `calibrate-release` 合并评分后再进入 `build-release` → `verify-release`。公共数据不能生成 ActionQualification，模板内手写资格会被校准器清空。

**已完成的代码合同**：State schema 15 的因果恢复、显式联合参数假设、结构化多层/多数量目录（旧 4096 上限只保留在非生产 legacy 枚举）、固定绝对 T、历史缺口重滤，以及 Observation/Belief/Value/Action/Authorized 的逐动作 Readiness 已进入 `main`。构建器和 Session 使用同一份 `ModelRelease::validate`，不再以隐藏态数量、`HawkesMark` 或 `Queue` 形状充当统计资格。

**仍未完成**：取得获授权的真实自身订单样本，并把已导出的未成交生存/删失、部分成交、延迟和净财富证据完整写回联合执行—价格—库存—财富核及相容 continue value；真实长期学习与原子模型更新、Maker 被动经营/学习订单的独立资金授权、Real 目标账户与 watchdog 服务器验收、incident 报告和全链路延迟实测也未完成。草稿 PR #115 的单槽、固定延迟和旧预热方向不作为生产实现；单分量留出分数也不能证明完整动作收益或尾部风险。详见[实施状态](docs/IMPLEMENTATION_STATUS.md)。

## 公开只读示例

```sh
cargo build --locked --release -p exchange-connectors
target/release/exchange-connectors --venue binance --environment live --symbol SOLUSDC query instruments
target/release/exchange-connectors --venue binance --environment live --symbol SOLUSDC shadow --config <mm-mkconfig 生成的 config.json>
```

配置由 `deploy/bin/mm-mkconfig.py` 从 Binance 实际 exchangeInfo 生成；`examples/` 中的配置含合成值、交易能力关闭，不能改个开关就作真实订单配置。
