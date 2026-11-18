# Binance USDC 永续做市系统（QR-Hawkes × Joint Bayesian × Certified QVI）

目标是让真实状态在声明支持域内得到可执行、有证据的决策；域外安全拒绝。工程完成不等于真实盈利，也不是 Real 授权。

**开发入口（Agent 必须按此顺序读）：** [最终设计](docs/FINAL_SYSTEM_DESIGN.md)（经济/数学/授权唯一规范）→ **[完整交付路线与每个 DoD](docs/CERTIFIED_QVI_IMPLEMENTATION_ROADMAP.md)**（按同一冻结版本验收）→ [并行 Agent 文件所有权](docs/AGENT_IMPLEMENTATION_PLAN.md) → [实施状态与历史证据](docs/IMPLEMENTATION_STATUS.md) → [数学证明/Unknown](docs/MATHEMATICAL_ACCEPTANCE.md) → [运行手册](docs/OPERATIONS.md) / [部署说明](deploy/README.md) / [协作规则](AGENTS.md)。唯一总控 [#107](https://github.com/highfreqymjz/binance-usdc-mm/issues/107)。

## 唯一生产架构

```text
真实 Binance 公共 L2/Trades + 私有订单/账户 + 官方规则/费率/请求额度
      │
exchange-connectors: 网络/因果接收/有效期/请求/发送协议/恢复
      │
mm-core: 单写者 Canonical / 精确 atoms / WAL / 真实 FSM
         QR-Marked Hawkes（市场物理强度、事件记忆）
         Joint Bayesian b(Z,Θ)（队列/隐藏成交/延迟/参数）
         一个 Joint K（观察、价格、Fill、mark、风险、资源、财富）
         一个固定 T/g 下的期望可清算净财富 Bellman/QVI
         ├─ 候选：合法价量层数、Keep/Cancel/Amend/Replace、复核 δ
         ├─ 数值：共享稀疏图/anytime/结构化动作组
         └─ 待完成认证：策略下界、最优安全策略上界、Residual、
             有证首达、真实统计/路径风险/终端退出；全域差距另报
      │
      ├─ Shadow：真实数据、真正 QVI/证据、硬 no-send
      └─ Real：另外的账户权限/风险/资金/T/g 授权 + 保护链才允许发送
```

**经济目标不变**：`V(S)=sup_{a∈A_adm(S)}Q(S,a)`，`S=(t,X,b,r)`；`T` 是绝对授权终点，`g` 是延迟/失败/未通知成交也必须计入的真实净财富处置。普通新增风险必须是交易所确证的 Post-only、目标账户 Maker=0；应急主动成交只属于单独授权减险/处置。无 RL、固定 spread/TTL/仓位比例、第二库存控制器或虚拟盈利模型。

**自适应订单量**：合法整数 lot 来自规则、当前授权资本及共同可达保证金/库存/退出风险。#182 的 `q_min·2^k` 是随资本变化的**优先候选**，不是全合法整数数量最优，未评估 lot 的 `scope_gap` 单列；无有效上界时标 Unknown。`ρ=notional/C_base` 是优化结果的归一化报告，不是固定百分比或 $500/$50,000 档位。

**发送能力**：内部 300 Hz 是有证轻量决策的研究目标，**绝非每秒 300 条交易所订单**。真实下单受当前 Binance/账户所有 ORDER_COUNT/REQUEST_WEIGHT 窗口、保护预留、已有队列价值和经济增量支配。性能目标为 Receive→Proposal P99.9 ≤5ms 与 Receive→Authorized Send P99.9 ≤10ms，**最新完整模型尚未实测达标**。

## 如何判断完成

按[四轮交付及八项关闭表](docs/CERTIFIED_QVI_IMPLEMENTATION_ROADMAP.md)验收同一冻结版本。域内缺少策略、价值或路径风险证据是未完成；经认证的 EconomicWait 和域外安全拒绝不是同一种结果。当前未提供完整联合验收包，不得据此开启普通 Real Maker。

## 只读入口（不会授予交易权限）

```sh
cargo build --locked --release -p exchange-connectors
target/release/exchange-connectors --venue binance --environment live --symbol SOLUSDC query instruments
```

Shadow 配置应由 `deploy/bin/mm-mkconfig.py` 使用目标账户和实际官方事实生成，并通过 [OPERATIONS](docs/OPERATIONS.md) 的 hard no-send 审核；示例配置含非真实占位值，不能通过修改开关直接发单。
