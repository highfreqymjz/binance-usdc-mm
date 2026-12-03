# 实现状态与实机证据

本页只记录 R3 连续做市合同的交付状态；唯一算法见 [FINAL_SYSTEM_DESIGN](FINAL_SYSTEM_DESIGN.md)，验收见 [MATHEMATICAL_ACCEPTANCE](MATHEMATICAL_ACCEPTANCE.md)。历史状态/旧计划见[固定版本](https://github.com/highfreqymjz/binance-usdc-mm/blob/602eaac4d4ca781d3ccdc05b99d561e25af8f493/docs/IMPLEMENTATION_STATUS.md)及 GitHub 记录，不是当前任务。最新审阅基线 [602eaac4 / #592](https://github.com/highfreqymjz/binance-usdc-mm/commit/602eaac4d4ca781d3ccdc05b99d561e25af8f493)（2026-12-02 23:17 UTC）。本次为文档同步，不声称新生产代码已验收。

## 当前阻塞与唯一依赖

| 阶段 | Issue / 实际交付 | 状态 |
|---|---|---|
| M0 | #409 K0/K8 唯一权威事实、非阻塞快慢路径、持久化/恢复/资源 | 部分实现；同版负载未验收 |
| M1 | #407 K1–K4；#409 公共更新接口。真实条件标记/冲击响应、有效 FIFO、命令与联合点经济核 | 首要数学阻塞，不能用区间中心/均分代替 |
| M2 | #407 K5–K6 固定参考 SMDP、局部日历及真实 U | 代数与部分实现已有，输入/发布/有限期/队列未验收 |
| M3 | #407 K7/K8 共享价量前缀、实时 Keep/Cancel/补单、真实 Diff 与发送 | #587 已恢复当前切面候选评分；最终共享/持续经营未验收 |
| M4 | #409 K8 最小私有执行校准，与 M2 按冻结接口并行 | 不学习策略；实际评分消费者未验收 |
| M5 | #410 K9 资本效用和实际责任授权/接管 | 等待批准和接管 |
| 贯穿 | #411 每个接管的旧入口/重复计算/旧文档退役 | 未完成 |
| 最终 | #408 同版数学、持续报价性能、真实经营和安全 | NotVerified；无新部署许可 |

M0 与 M1 可在不重叠文件并行；M2 依 M1，M3 依 M1/M2 与必要 M0；M4 接口在 M1 冻结，M3 后验收真实消费；M5 获批接管，#411 贯穿；#408 只在源码/数学合同完整、维护者批准实际 release 后验收。不要先部署阶段模型以寻找尚未实现的数学缺陷。

## 已知证据及待复核

- [负责人 22:15 UTC 回复](https://github.com/highfreqymjz/binance-usdc-mm/issues/485#issuecomment-7360219786) 接受冻结策略绕过实时评分的六项问题，并报告阶段版本未部署、旧实例平仓无单；这不是最新服务器直读。
- [21:50 UTC 报告](https://github.com/highfreqymjz/binance-usdc-mm/issues/485#issuecomment-7359773622) 当时权益49.747 USDC、零持仓/挂单、CPU steal约63%、public ingress overload；旧版现场不能证明最新代码的能力。
- [#587](https://github.com/highfreqymjz/binance-usdc-mm/pull/587) 接回当前 cut 的 point review law 评分；[审计](https://github.com/highfreqymjz/binance-usdc-mm/issues/407#issuecomment-7360874580) 定位该基线全域几何/逐候选核、双腿及有限期近似问题。#588–592 修改 select/engine/session，其中 #592 增加 slow Core commit 阶段日志；未在本次逐行验证全部改动，原缺陷是否已修复需在最新源码按 K 验收，不重复宣称已修复或仍存在。
- [#408 高频验收](https://github.com/highfreqymjz/binance-usdc-mm/issues/408#issuecomment-7360881772) 的完整要求已归入正式数学与经营验收。最新真实部署身份、覆盖、补单、净收益和 P99 无独立证据。

## 负责人交接 2026-12-03 02:50 UTC（belugaming / Claude）

基线 main [116e1249](https://github.com/highfreqymjz/binance-usdc-mm/commit/116e1249)。Trader 已停：02:30:51 UTC 因主机 CPU 额度耗尽（steal 75–80%）公共行情积压、重连超预算自行退出，Watchdog 接管并平仓；持仓 0、无挂单，净财富 49.68 USDC（当晚起点 49.78）。在同版源码合格且额度恢复前不再启动，启动前先向维护者报告。

**本轮偏离 R3，已承认，正在改回（PR 未合并，owner：负责人的 K7 合规分支 `wp-g71/r3-k7-conformance`）**

| PR | 偏离 | R3 条款 |
|---|---|---|
| #609 | 空侧在净改善不为正时也强制发单；删除经济 Cancel 候选 | K7「普通动作仅在净改善为正时取赢家」「负 Edge 不刷量」；动作域含 Cancel；§0 禁止强制交易 |
| #614 | 加仓方向固定取最小量 | K7「不按固定价差/手数/资金百分比裁剪」 |
| #611、#612、#613（部分） | 无私有证据时以区间上端、0、Post 延迟作点值 | K8、§14「不从支持造点预测」「基础规律缺失则诚实报告」 |
| 流程 | 当晚十余次部署寻找未实现逻辑，耗尽 CPU 额度 | 本页「不要先部署阶段模型以寻找尚未实现的数学缺陷」 |

**已合并、方向与 R3 一致，但同版现场均 NotVerified**

- K7 共享价量扫描 #598（实测决策约 1000 ms → 中位 66 ms，旧版数据）。
- §2.2 Official Mark 保留原生精度 #607；约束乘子逐窗更新 #608（未逐条对照 K4/K9）。
- K6 队列续值 #610、#615：只在参考 touch 上成立，touch 变化即按撤单处理；未做到「真实回到无单状态」。#615 部署后遇限速即回滚，未观测。
- K0：恢复读不等 fsync、读响应组提交 #604；传输/时限失败的恢复周期重试不 Trip #606；Decision 后台写盘 #606/#612；轻量刷新与自有成交竞态改为重读 #613；控制快照续期不被模型更替打断 #617。
- K8：发送前绑定只含订单/持仓/模型身份 #613；与 K7「不发送过时经济结论」的关系未核对。

**实测到的阻塞（证据在 #485 当晚评论与 #mm-status）**

- CPU：事件线程与学习线程各需约一个核；事件线程约 60% 在 `joint::numeric::stability_certificate` 及相关矩阵收集/分配（10 s perf，02:28 UTC）。突发型 2 vCPU 额度耗尽后不可持续。
- 执行证据在 Watchdog 接管后为空（队列服务份额、拒单率、确认延迟），此后所有候选 Unknown；持久化/恢复位置待 K7 合规分支报告。
- `/fapi/v1/exchangeInfo` 一步在事件线程 1.2–1.5 s，约每 13 分钟一次。
- 02:00–02:17 UTC 曾双边在簿并改价（当时为偏离 R3 的版本，不作为合格证据）。

**进行中（各一名写入者，文件不重叠）**

| 任务 | K | 写入范围 |
|---|---|---|
| 事件线程 CPU 热点 | K0/#409 | `mm-core/src/joint/*` |
| exchangeInfo 移出事件线程 | K0/#409 | `auto_recovery.rs`、`service.rs` |
| 覆盖/空档归因/分段延迟记录 | #408 | `runlog.rs`、`daemon.rs`、`status.rs` |
| 条件冲击响应进入经济核 | M1/K1/#407 | `joint/hawkes.rs`、`online.rs`、`control/market.rs`、`mark_risk.rs` |
| K7 合规修复 | K7/#407 | `control/select.rs`、`model.rs`、`engine.rs` |

**下一操作**：K7 合规分支合并后，开 K2（队列分布信念与公共基础规律）、K5/K6（续值到真实无单状态）；之后才谈 release。

## 交接（负责人维护）

每轮写明 owner、base SHA→PR、目标 K、输入输出/实际消费者、证据与通过项、覆盖/资源/数学误差、遗留删除、未完成与下一操作。当前优先 M1 与不冲突 M0；共享曲面接口冻结后可开发 M2/M3，但不能以伪点律或旧快照宣称接管。记录 CPU 积分/steal 与内存压力分别归因。现有证据日志按日期归档；不得把历史结果或研究假设复制为当前实现。最终真实性能/经营证据以 #408 同版为准。
