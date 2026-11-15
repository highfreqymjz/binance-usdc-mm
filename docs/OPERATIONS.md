# 运行手册：当前可执行入口与最终生产要求

**目标规范**：[FINAL_SYSTEM_DESIGN.md](FINAL_SYSTEM_DESIGN.md) §2、§9、§12–17。**代码状态**：[IMPLEMENTATION_STATUS.md](IMPLEMENTATION_STATUS.md)。首版仅 Binance USDⓈ-M 单市场，产品运行模式只有 **Shadow Run** 与 **Real Run**。Recorder、Capture、Query、Stop、Watchdog、预热和显式发布是辅助职责，不另成策略模式。

## 当前真实只读命令（不是正式 Real）

```sh
cargo build --locked --release -p exchange-connectors
BIN=target/release/exchange-connectors

$BIN --venue binance --environment live --symbol BTCUSDC query instruments --state-dir /tmp/mm-public
$BIN --venue binance --environment live --symbol BTCUSDC capture --seconds 5 --output /tmp/mm-public.ndjson --state-dir /tmp/mm-public
$BIN --venue binance --environment live --symbol BTCUSDC shadow --config <mm-mkconfig 生成的 config.json>
```

以上 `BTCUSDC` 仅是语法示例，产品/账户权限/可访问地区须另行确认。`shadow` 是唯一 Shadow 入口：没有 `model_release_file` 时只读采集真实公开事实，runlog 与退出报告（`model` 字段）写 `ModelUnavailable`，不产生候选也不启用简化策略；有 SHA256 绑定的合格 Release 时记录 no-send QVI 候选。`shadow` 必须配置 runlog，并拒绝 private、execution 与 control socket。`real`是 Real 服务入口，需要单独授权。

## API 权威数据与配置

- 启动从 Binance 真实 `exchangeInfo`、Server Time 等获取产品/合约状态、Tick、Step、交易能力和请求限额；公开 WS/REST 使用 Depth Snapshot + Delta、BBO、aggTrade、mark/index/reference、Funding及必要的实际源。严格依数据有效期和缺口合同处理。
- **获授权账户**分别从实际 API 查询 `commissionRate`、账户/逐仓/持仓、保证金/杠杆档位、真实全部活动订单（含适用条件/Algo）、User Trades、Income/Funding、私有事件/当前限额。不能用示例费用、初始化现金或旧规则假装当前账户事实。
- Real 首单之前，实际 Maker 费率必须严格为零，产品/账户/地区资格、模型 Release、风险委托、可达库存、WAL/fencing、可用保护预算、独立 watchdog 和已生效的交易所 dead-man 都须核验；关键事实未知或过期禁止新风险。
- `examples/` JSON 是**当前接口的合成工程夹具**，不能改一个 `trade=true` 或执行开关当作真实交易配置。交易所事实由 Connector 动态查询，风险委托来自用户明确授权，参数来自校准过的冻结 Release。
- 凭据只通过有严格文件权限的 `BINANCE_API_KEY`/`BINANCE_API_SECRET` 或明确允许的凭据引用；不写入代码、Git、日志/incident，也不得赋予提现或转账权限。受限地区/451/403 直接锁定，不切 host 绕过。

## Shadow 预热及冻结模型

1. Bootstrap：获取规则、时钟、市场有效性，构造原始来源与 canonical 事实。
2. Warmup：真实行情维持 L2、Hawkes 记忆、联合后验、观测年龄与因果时间推进。
3. 没有合格 Release 时只做无发送采集及非热路径的真实样本统计/显式构建；短预热不足以证明 Hawkes/自有执行核已识别，不允许模板数值填充。需要长期训练证据时独立保留可溯源样本，**不要把 60 秒 Debug 环当成模型数据集**。
4. Release 包绑定样本/参数、联合财富与成交量控制核、继续价值、风险/动作支持、误差及 hash；经过明确的审核发布后加载。Real 重启**只加载批准的冻结模型**，不后台训练或自动晋级。

离线发布步骤在 `exchange-offline`（`--no-default-features --features offline-tools`，不含发送入口）：`export-training`（经生产 Session 读取 Shadow evidence WAL，导出已观测批次）→ `warmup-build`（从该数据集直接生成完整联合 `ReleaseBuild`）→ `build-release` → `verify-release`。`calibrate-release` 仍可按手写 `Plan` 拟合，但不是预热主路径。

服务器上一条命令完成预热：`sudo systemctl start mm-warmup@<instance>`（`deploy/bin/mm-warmup`，最低 CPU/IO 优先级）。它导出实例自己的 evidence WAL，用 `<instance>/warmup/{spec,mandate}.json`（首次从 `/opt/mm/share/warmup/` 复制）构建、校验，把 release 放进实例目录、写入 `model_release_file`，再重启 `mm-shadow@<instance>`，Shadow 续跑同一 WAL 并加载模型。任何一步失败都保持原状（`ModelUnavailable`）。实例配置必须带费率表（`mm-mkconfig.py --maker-fee-millibp/--taker-fee-millibp`），release 的合约与实例合约必须一致。

`warmup-build` v1 模型（`crates/exchange-connectors/src/warmup.rs` 文件头写全了每个数的来源）：
- 每侧 1 个挂单槽、1 手（只支持 1 手即满足 minNotional 的品种）、库存 ±1；动作为加入最优价、撤单、等待。
- 状态轴：两侧 `QuoteEdge` 与主动买/卖 Hawkes 记忆，一个隐藏状态。
- 主动成交按方向 × 量分箱的标记 Hawkes（留出段对泊松评分）；盘口/ticker/mark 批次作为条件证据。
- 自有成交 = 对手主动成交量超过前方排队量（真实最优档深度中位数，忽略前方撤单，偏保守）。
- 命令延迟用实测网络往返作先验，并设下限（默认 20 ms）。
- 五项误差全部重解得出：statistical 扰动、event_tail 时域加倍、belief_compression 排队两端、structural 延迟 ×0.5/×2、action_restriction 增加落后一档挂单。
- **自有延迟与自有成交毒性公开数据无法识别，Real 不因该 release 放开。**

## 真实执行、故障撤单与恢复

**本仓库尚未交付已验证的“一键 Real”部署。** 本次文档修改不授予任何账户写操作。最终启动必须：

1. 验证 Linux 发布身份、配置/模型/真实规则、资产、账户/委托权限；取得独占发送 term，校验并恢复 WAL/私有/REST 重叠事实，确认未知与外部订单。
2. 在任何新增风险订单之前由交易所 API 成功建立 `countdownCancelAll`，并确认健康许可的续期。独立 watchdog 的 fencing 和紧急 Cancel All/查询权限必须事先验证。
3. 新单必须取得精确资金/限额预留、风险与模型有效性及 **durable-before-send** 凭证；发送结果不明必须保留 UNKNOWN，不凭超时重发。
4. 正常 stop、程序卡死、信号、WAL/磁盘/网络/行情/私有账户失效都要 `FreezeNewRisk → FenceSender → CancelAll(ordinary + applicable algo/conditional) → Query/Reconcile → Approved ReduceOnly Exit → Verify Clean/Unclean`。没有真实查询/最终成交证据不得宣称无挂单。
5. 独立 watchdog 不能在主程序失效后一直续期 dead-man，也不可以扩大敞口、启动第二策略或盲目平仓未知方向。交易所不可达时继续标注 `ExchangeUnreachable / ResidualOrders / ResidualPosition / Unclean`。

**取消全部活动订单不等于净仓位为零**；适用的 reduceOnly/MARKET/IOC、资金及退出成本须由用户委托和真实交易规则批准。软件版本回滚也不会撤销已经成交的交易。

## 日志、误差分析和延迟

| 数据 | 要求 |
|---|---|
| 每次模型决策的时间链 | `t_receive / decode / book / observe / belief / qvi / proposal / admit / durable / send / ack / private / reconciled`，本地耗时用单调时钟，外部时钟保留偏差/不确定区间 |
| 正常全量 Debug | **默认 60 秒**、可配置 30–60 秒；另有条数/字节/磁盘界，避免无限数据平台。若磁盘全坏，停止新增并交独立保护 |
| WAL/资金事实 | Durable Intent、订单/成交/费用/Funding、账户/UNKNOWN、保护授权/恢复水位，按未决状态及合规留存；**不受 60 秒覆盖** |
| Incident Bundle | 自动冻结模型预测残差、支持外、订单竞态、WS 缺口、尾延迟、WAL/磁盘/预算错误的事前/事后窗口及可疑层级 |
| 性能 | 目标 Receive→Proposal P99.9 ≤5ms；Receive→Admitted Send P99.9 ≤10ms，**均未证实已达标**；还需 ACK/私有/核账、WAL、模型分阶段直方图 |

事故报告保存 `incident_id`、实际证据、模型/代码/规则/账户身份、第一处分歧、预测/观测与错误/风险边界；报告的怀疑原因不等于已修复，禁止自动更改策略和参数。所有日志必须去除密钥、签名 URL 和账户隐私。

## Linux 构建、安装、升级

在本地完成开发审查和 Mathematica 数学推导；使用匹配目标架构/ABI 的 Linux 构建环境与锁定 Rust 工具链/Cargo.lock 产生不可变 Release。上传版本目录、验证二进制和模型 SHA、原子切换 `current`，目标服务器只做真实 Shadow、手动批准 Real、保护/恢复；不在繁忙交易主机编译、不建 CI 或 Kubernetes。

建议路径布局（目标，当前安装器**未**全部实现）：

```text
/opt/mm/releases/<build-sha>/        immutable binary + manifest
/opt/mm/current                      symlink to approved release
/etc/mm/                             instance + credentials, restricted
/var/lib/mm/model/                   approved model release
/var/lib/mm/state/                   durable WAL/checkpoints
/var/lib/mm/logs/rolling/            bounded 60-second debug
/var/lib/mm/logs/incidents/          retained failure bundles
/var/lib/mm/logs/reports/            metrics and true-account reports
```

**当前** `deploy/bin/mm-install.sh` 只安装单 Shadow launcher/unit（`mm-shadow-run` / `mm-shadow@`）、`exchange-connectors` 与 `exchange-offline`；它还不是最终生产安装器。仍待完成：受限 Real 主服务、fenced watchdog、不可变发布/回滚。旧文件/服务删除前必须先处理现有 WAL/订单与真实账户归属。

## 最小人工验收记录

不跑 GitHub CI、不新增大型测试系统。每个关键变更在目标 Linux 上按影响范围留下 **真实执行过的** 记录：提交 SHA、模型/配置 SHA、主机/内核/CPU、时间、实际 Binance 公开或获授权私有事实、命令、接收/决策/发送延迟、账务/UNKNOWN 与 Cancel/Watchdog 结果、人工权限与未验证项。数学证明、历史模拟或代码浏览不等于实网状态机已核验。

对于故障语义，只核对确实可能损失资金的最小必要项：快照缺口、事实/费用不确定、撤单期间成交、ACK/UNKNOWN、部分成交、WAL 前后断电、fencing 接管、失联时交易所 dead-man 与最终活动订单核对。无法证明则让 Real 维持禁止新增状态，不用真钱赌未知行为。
