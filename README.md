# Binance USDC 永续做市系统

最终目标：**一个 `mm-core`、一个 `exchange-connectors`、Shadow Run 和 Real Run 两种模式**。唯一目标产品为 Binance USDⓈ-M 独立单账户/USDC 永续交易对实例；全部能力**一次性交付，不设第一版/第二版**。在**固定绝对授权期限 T** 内以合法 Post-only/Maker 提供流动性承担新增风险，主动成交仅用于授权减险/清算；在方向/资金/尾损/学习预算约束下只优化**期望可清算净财富**，真实成交量仅为 KPI；不保证盈利。

**文档权威：**[最终设计](docs/FINAL_SYSTEM_DESIGN.md) → [多 Agent 实施与文件所有权](docs/AGENT_IMPLEMENTATION_PLAN.md) → [当前实施状态](docs/IMPLEMENTATION_STATUS.md) → [运行手册](docs/OPERATIONS.md) → [部署说明](deploy/README.md) → [协作规则](AGENTS.md)。任务以[总控 #107](https://github.com/highfreqymjz/binance-usdc-mm/issues/107)为唯一主线。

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

**仍未完成（审查截至 2026-11-16）**：完整因果联合 K、参数索引 Hawkes 记忆与无消息更新的一致价值算子、全动作范围和 scope gap 证明、真实 T 后 G_g/路径风险界、成熟自身订单的完整经济资格、最新目标 Linux 完整 QVI Shadow 和 Real 保护/核账验收。生成式 release-plan/release_builder 已有源码，不应再说仍需手写 ReleaseBuild 模板。待集成 PR #145 不是 main 已合并。Engine::commit 对含 Value 的 State 深克隆、Real launcher private 模式冲突、WAL/fencing 尾延迟核验列入现有 Issue；职责见 [多 Agent 计划](docs/AGENT_IMPLEMENTATION_PLAN.md)。

**模型准入**：构建、`verify-release`、Shadow/Real 安装都调用同一个 Core `ModelRelease::admit`：必须有真实数据的分量留出资格、全部已知误差项；能增加风险的 Release 还要有联合 b(Z,Θ)、结构化执行模式、固定 T 和逐动作真实自身订单资格。不再检查隐藏状态个数或是否有 Hawkes/Queue 项。分量资格必须来自同一次校准（数据、计划、拟合报告的 sha256 写在资格里），`verify-release --dataset --plan` 重新计算校准并要求结果完全一致；声明了基线却没有基线分数的分量算 Unknown。只要有一个能加风险的动作缺少自身订单资格，整个 Release 只能做诊断 Shadow，不开任何新增风险（继续价值里算进了不合格动作）。分量资格只证明该分量，不是完整多档自身执行的经济/风险资格。草稿 PR #115 已过时、不合并。详情见[实施状态](docs/IMPLEMENTATION_STATUS.md)。

## 公开只读示例

```sh
cargo build --locked --release -p exchange-connectors
target/release/exchange-connectors --venue binance --environment live --symbol SOLUSDC query instruments
target/release/exchange-connectors --venue binance --environment live --symbol SOLUSDC shadow --config <mm-mkconfig 生成的 config.json>
```

配置由 `deploy/bin/mm-mkconfig.py` 从 Binance 实际 exchangeInfo 生成；`examples/` 中的配置含合成值、交易能力关闭，不能改个开关就作真实订单配置。
