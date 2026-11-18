# Binance USDC 永续做市系统（QR-Hawkes × Joint Bayesian × Certified QVI）

> **目标是完整可执行的自适应 Maker，不是已经赚钱或具备 Real 资格的系统。** 本页对应 2026-11-18 UTC 源码审查基线 `4c17feb`；执行前始终重新核对最新 `main`。当前状态：**真实 Shadow 能处理部分联合行情/后验，但完整数学资格、真实自身订单统计、路径风险、退出 g 和最新 Linux P99.9 尚未闭合；#191 定位到后验分支容量溢出，普通新增风险 Real 被明确阻止**。

**开发入口（Agent 必须按此顺序读）：** [最终设计](docs/FINAL_SYSTEM_DESIGN.md)（经济/数学/授权唯一规范）→ **[完整交付路线与每个 DoD](docs/CERTIFIED_QVI_IMPLEMENTATION_ROADMAP.md)**（最新版可执行步骤）→ [并行 Agent 文件所有权](docs/AGENT_IMPLEMENTATION_PLAN.md) → [实施状态与历史证据](docs/IMPLEMENTATION_STATUS.md) → [数学证明/Unknown](docs/MATHEMATICAL_ACCEPTANCE.md) → [运行手册](docs/OPERATIONS.md) / [部署说明](deploy/README.md) / [协作规则](AGENTS.md)。唯一总控 [#107](https://github.com/highfreqymjz/binance-usdc-mm/issues/107)。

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
             有证首达、全域 scope gap、真实统计/路径风险/终端退出
      │
      ├─ Shadow：真实数据、真正 QVI/证据、硬 no-send
      └─ Real：另外的账户权限/风险/资金/T/g 授权 + 保护链才允许发送
```

**经济目标不变**：`V(S)=sup_{a∈A_adm(S)}Q(S,a)`，`S=(t,X,b,r)`；`T` 是绝对授权终点，`g` 是延迟/失败/未通知成交也必须计入的真实净财富处置。普通新增风险必须是交易所确证的 Post-only、目标账户 Maker=0；应急主动成交只属于单独授权减险/处置。无 RL、固定 spread/TTL/仓位比例、第二库存控制器或虚拟盈利模型。

**自适应订单量**：合法整数 lot 来自规则、当前授权资本及共同可达保证金/库存/退出风险。#182 的 `q_min·2^k` 是随资本变化的**优先候选**，不是全合法整数数量最优，其他 lot 的 `scope_gap` 必须单列 Unknown。`ρ=notional/C_base` 是优化结果的归一化报告，不是固定百分比或 $500/$50,000 档位。

**发送能力**：内部 300 Hz 是有证轻量决策的研究目标，**绝非每秒 300 条交易所订单**。真实下单受当前 Binance/账户所有 ORDER_COUNT/REQUEST_WEIGHT 窗口、保护预留、已有队列价值和经济增量支配。性能目标为 Receive→Proposal P99.9 ≤5ms 与 Receive→Authorized Send P99.9 ≤10ms，**最新完整模型尚未实测达标**。

## 2026-11-18 已有代码 vs 未完成

| 已合并的局部能力 | 不能据此宣称完成的部分 |
|---|---|
| #180 共用 Full/Restricted 稀疏图；#184 带宽包络的 anytime 叶子 | 叶子之后的路径风险、紧的连续首达数值证书 |
| #175 / #166–168 认证的宽 Q/终端包络 | 真实正优势所需的策略下界和安全上界 |
| #188 把 `template_scope_upper` 和全合法 `scope_gap` 分开 | 任意合法价量/层数/DAG/δ 的全面覆盖与上界 |
| #189 flat state 时 `V_safe=0`、立即执行 g 的条件性下界 | 真正的 Keep/Cancel 共同随机驱动耦合、残差验证；即刻 g 的提前权限和同策略风险 |
| #182 比例化候选；#187/#189 / `4c17feb` 请求单位/schema | 全整数数量最优、未来额度恢复、安全命令及真实服务器时间的不确定区间 |
| 单写者、真实订单/资金事实、WAL/Fencing/Watchdog、过滤/退出部分实现；#191 改善 ComputeDeadline 定位 | latest SHA Tokyo Shadow P99.9/RSS；真实 Own Fill 经济支持、首次越界、ADL 和 g 的全部失败分支 |

**当前特别危险的四个 P0（详见[路线图 §2](docs/CERTIFIED_QVI_IMPLEMENTATION_ROADMAP.md)）：** (1) `BudgetLeaf` 不能凭没有后续节点证明未来风险 Clear；(2) `r+J_g(S')−ε_g` 只能在 t<T 立即处置确实合法且绑定同一后续策略及风险证书时使用；(3) QVI 根请求时间不能把真实服务器不确定性假定为零、保守不 refill 不能冒充安全最优值上界；(4) #189 对每个候选重新 `solve_sparse` 处置可能令延迟回退。

**普通新增风险仍被源码 `risk_actions_qualified()` 的诊断保护拒绝。** 不允许直接改为 `true`；必须有共同合法域的实际前瞻经济认证、路径/退出/授权和真实 Own Order 证据。

## 当前最短开发路线

1. **#107** 冻结联合 K→Generator/Residual/PathCertificate/API、固定 T/g、文件 Owner 与验收表。
2. **#110 + #58 + #54/#108** 修复叶子未来风险、即刻 g 合法性、服务器记账时间/多窗口预算及重复处置求解。
3. **#96 + #56 + #58** 从真实 Hawkes/Joint K 生成可观察信息生成元、已认证弱首达作用于候选价值、解析自融资鞅项（条件成立才消去）、生成元残差/尾界的独立证明。
4. **#110** 用单一 QVI 的可实施策略下界 `L_{π_a}` 与最优安全策略上界 `U_safe` 比较，配对 Keep/Cancel 加速，完整价量动作分组上界证明遗漏范围；要求 `L_{π_a}>U_safe` 才有模型内正优势资格，仍不自动获得 Real 权限。
5. **#96/#58/#54/#55** 补真实自身执行统计、随机路径首次越界、在途/退出/ADL/失联、执行因果及 WAL 保护；#109/#111/#112 最后在最新完整硬 no-send Shadow 上实测。
6. **#107** 仅在 §16 的数学、统计、协议、性能、账户许可与**另行用户授权**全部满足时裁定是否允许 Real。

只维护两个 Rust crates 和真实 Shadow/授权 Real；**不建立 CI/Actions、第二策略、虚拟撮合、合成 PnL、回放做市平台或第三 crate**。允许必要手工 Rust 编译、数学定向证明和真实 Shadow，但没运行就标 `NotVerified`。历史 PR、旧状态 SHA 和文档证据不得自动代替新提交的验收。

## 只读入口（不会授予交易权限）

```sh
cargo build --locked --release -p exchange-connectors
target/release/exchange-connectors --venue binance --environment live --symbol SOLUSDC query instruments
```

Shadow 配置应由 `deploy/bin/mm-mkconfig.py` 使用目标账户和实际官方事实生成，并通过 [OPERATIONS](docs/OPERATIONS.md) 的 hard no-send 审核；示例配置含非真实占位值，不能通过修改开关直接发单。
