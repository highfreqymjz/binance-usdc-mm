# 当前实施交接（非设计文档）

唯一设计及数学/经营验收见 [FINAL_SYSTEM_DESIGN](FINAL_SYSTEM_DESIGN.md)。任务边界见 #406–411，#485 协调集成并汇总证据。此页记录进度与阻塞。

## 2026-12-03 R3 定稿与集成状态（源码基线 6ef86395）

- main 已合入 #624、#627、#632、#637、#656–658、#661、#662。C8 的拒单上界已修正独立性近似。各生产消费者仍须按定稿核对相关性、时钟、概率质量与正优势。
- Claude/belugaming 负责集成。下表为 2026-12-03 核对的工作 PR 与作者，配对 PR 由负责人协调同一调用链的写入和复验。

| 集成次序 | 工作 PR 与作者 | 待验收的实际消费者与阻塞 |
|---|---|---|
| M1 条件核 | [#659](https://github.com/highfreqymjz/binance-usdc-mm/pull/659) belugaming、[#664](https://github.com/highfreqymjz/binance-usdc-mm/pull/664) 仓库维护者 | 联合截断及误差、相关触达和局部拒单支持进入真实核；可用无单参考可评首个 Post 周期 |
| M2 有限期参考 | [#660](https://github.com/highfreqymjz/binance-usdc-mm/pull/660) belugaming、[#663](https://github.com/highfreqymjz/binance-usdc-mm/pull/663) 仓库维护者 | 实际周期未尽责任、Funding、请求额度、动作差误差和自适应日历；无证外推待移除 |
| M4 执行反馈 | [#638](https://github.com/highfreqymjz/binance-usdc-mm/pull/638) belugaming | 概率质量、唯一成熟标签、水位及真实评分前消费 |
| M3 实时曲面 | [#639](https://github.com/highfreqymjz/binance-usdc-mm/pull/639) belugaming | 去掉零拒单率代理及 Wait 参考门，核对在途、完整 Keep/撤改、预算内选择及终态补单 |
| M0、M5 与退役 | #409、#410、#411，由 #485 排定写入者 | CPU/steal、可达域及共享表；全部资本消费者统一 K4，继续执行已用额度及保护；接管后删除旧入口与兼容解码 |
| 同版验收 | #408，由负责人协调并经维护者批准 | 数学与源码、完整决策 P99≤5 ms、同版接管、真实在簿/补单、费用/Funding 与净财富均待证 |

#650 仅用于定位热点。#396 建议退役，#564 待确认有效消费者接管后退役。工作 PR 及本次文档定稿均不作为同版生产通过证据。下一步先核对 #659/#664 在当前主线上的集成差异，沿 #485 汇报实际结果。

## 历史现场与源码证据 2026-12-03（负责人交接）

现场报告基线 main [116e1249](https://github.com/highfreqymjz/binance-usdc-mm/commit/116e1249)。Trader 已停：02:30:51 UTC 因主机 CPU 额度耗尽（steal 75–80%）公共行情积压、重连超预算自行退出，Watchdog 接管并平仓；持仓 0、无挂单，净财富 49.68 USDC（当晚起点 49.78）。在同版源码合格且额度恢复前不再启动，启动前先向维护者报告。

**历史偏离与当前修复状态（#619 已合并，实际消费者仍待验收）**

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
- 执行证据在 Watchdog 接管后为空（队列服务份额、拒单率、确认延迟），此后所有候选 Unknown。原因：交还后的账本没有学习检查点同切面的 Core 检查点，热恢复被拒，重建只看到分叉后的记录，空统计随后覆盖已安装执行律。修复见 [#625](https://github.com/highfreqymjz/binance-usdc-mm/pull/625)（#409 K8；带缺口续接、中断删失、执行律发布保护；[运行手册](OPERATIONS.md#学习统计的持久化)列出交还须保留的文件）；源码已过 `cargo check`，接管/交还同版现场 NotVerified。
- `/fapi/v1/exchangeInfo` 一步在事件线程 1.2–1.5 s，约每 13 分钟一次。
- 02:00–02:17 UTC 曾双边在簿并改价（当时为偏离 R3 的版本，不作为合格证据）。

**当时划分的写入范围**

| 任务 | K | 写入范围 |
|---|---|---|
| 事件线程 CPU 热点 | K0/#409 | `mm-core/src/joint/*` |
| exchangeInfo 移出事件线程 | K0/#409 | `auto_recovery.rs`、`service.rs` |
| 覆盖/空档归因/分段延迟记录 | #408 | `runlog.rs`、`daemon.rs`、`status.rs` |
| 条件冲击响应进入经济核 | M1/K1/#407 | `joint/hawkes.rs`、`online.rs`、`control/market.rs`、`mark_risk.rs` |
| K7 合规修复 | K7/#407 | `control/select.rs`、`model.rs`、`engine.rs` |

**#411 退役与一次性部署准备（[#643](https://github.com/highfreqymjz/binance-usdc-mm/pull/643)，base main 366b883a）**

- 已删：`docs/evidence/*.json`（无引用的旧拟合与已退役 Learner 证据）；`mm-report.py` 读取的 4 个已不存在的旧格成交字段。检查点/WAL 只接受当前 `STATE_VERSION`，无旧格式兼容解码。
- 待他人接管后删：`select.rs` `EconomicQualification::QuotePresence`（只为 12-03 当夜旧 WAL 保留；#639 的改动删除它，#639 尚未合并）；`public_learning.minimum_records/holdout_fraction/window_receipts` 与 mandate 的 `evidence_window_seconds/minimum_window_fills`（§16.4 固定窗口/样本数嫌疑，归 public_learner 与 K9 写入者，接管后同步删 `mm-mkconfig.py` 字段）。#411 不能因本 PR 关闭。
- 部署入口：[新实例一次性部署清单](OPERATIONS.md#新实例一次性部署清单新实例新-wal)（新实例、空 WAL，按 §16.4 顺序，每步条款与通过条件）；新增 `deploy/bin/mm-mkpolicy.py`，沿用已审授权，只换部署身份与批准的开始时刻、T、T_g，已进发布白名单。构建只用默认 `live-orders`（`offline-tools` 已不存在）。本机 Zig 交叉构建 x86_64/glibc 2.39 通过（a5da6f69 时 release `6531ea4c…`，glibc 需求上限 2.35）。
- 部署前须核清旧实例 db2d8a9f 的真实订单、在途、仓位、费用和已消耗授权，保留 `wal-verify` 证据。该实例在 T 前停止、无关账切面，经营报告记 NotVerified。新目录与 WAL 不能重置已用额度。维护者负责确认延续现行责任的可验收配置或明确批准替代授权，并给出开始时刻、T、T_g。

负责人每轮只更新此页实际 owner、base→PR、消费者、证据、阻塞、下一操作；历史回执在 #485 和 Git 历史，不新增并行设计。此页不授予部署、发单或资本权限。
