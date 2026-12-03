# 当前实施交接（非设计文档）

唯一设计及数学/经营验收见 [FINAL_SYSTEM_DESIGN](FINAL_SYSTEM_DESIGN.md)，唯一任务清单见 #406–411，协调见 #485。此页只记最新工作状态，不重复设计或保留历史实施计划。源码审阅基线 [f67fdcd7](https://github.com/highfreqymjz/binance-usdc-mm/commit/f67fdcd7e2a21d5cc2933acede475485f70ede16)；#593 已合并，#619 恢复正优势/经济 Cancel/合法可变数量，#620 保留历史资格解码。上述不等于实机通过。

## 2026-12-03 R3 源码复核（基线 88f42da7）

- #407 K3/C8（#659 基线 64f172b5，集成 #662）：参考周期的下游目前只接受点转移、收益和持时，拒单支持非单点时标为 Unknown。日历截断改用应答与触达的边际上界来约束联合事件，保留相关性反例。冷启动区间仍需进入实际参考排序，请求成本误差和从 Post 起算的周期尾界仍待接通；#663 补充有限期消费者。
- #407 C8：`control/fill.rs` 的冷启动上界按每行质量与未应答边际质量的较小值计算，缺失质量按最坏情况保留。相关行反例和无效质量回归已加入，`cargo test --workspace --locked --offline` 共 27 项通过。基线已具备拒单证据记录，生产经济消费者仍在 #659、#638、#639 的工作分支；集成时保留共享计算并按 #638 核对应答时钟。
- #624、#627、#632、#637 及 #656–658 已合并。当前验证顺序是 #659 截断误差、#660 有限期续值、#638 私有执行校准、#639 Live 估值。#660 超时外推缺少可证明误差界，#639 尚缺满足 5 ms 的同版证据。#411 随实际消费者退役，#408 现场与 #410 资本授权均待验收。

## 负责人交接 2026-12-03 02:50 UTC（belugaming / Claude）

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

**进行中（各一名写入者，文件不重叠）**

| 任务 | K | 写入范围 |
|---|---|---|
| 事件线程 CPU 热点 | K0/#409 | `mm-core/src/joint/*` |
| exchangeInfo 移出事件线程 | K0/#409 | `auto_recovery.rs`、`service.rs` |
| 覆盖/空档归因/分段延迟记录 | #408 | `runlog.rs`、`daemon.rs`、`status.rs` |
| 条件冲击响应进入经济核 | M1/K1/#407 | `joint/hawkes.rs`、`online.rs`、`control/market.rs`、`mark_risk.rs` |
| K7 合规修复 | K7/#407 | `control/select.rs`、`model.rs`、`engine.rs` |

**下一操作**：完成 M1 条件响应/公共基础执行与 K2、K3，再完成 K5/K6 真实续值，K7 继续按实际消费者验收；全部合格且维护者批准后才谈 release。

**#411 退役与一次性部署准备（[#643](https://github.com/highfreqymjz/binance-usdc-mm/pull/643)，base main 366b883a）**

- 已删：`docs/evidence/*.json`（无引用的旧拟合与已退役 Learner 证据）；`mm-report.py` 读取的 4 个已不存在的旧格成交字段。检查点/WAL 只接受当前 `STATE_VERSION`，无旧格式兼容解码。
- 待他人接管后删：`select.rs` `EconomicQualification::QuotePresence`（只为 12-03 当夜旧 WAL 保留；#639 的改动删除它，#639 尚未合并）；`public_learning.minimum_records/holdout_fraction/window_receipts` 与 mandate 的 `evidence_window_seconds/minimum_window_fills`（§16.4 固定窗口/样本数嫌疑，归 public_learner 与 K9 写入者，接管后同步删 `mm-mkconfig.py` 字段）。#411 不能因本 PR 关闭。
- 部署入口：[新实例一次性部署清单](OPERATIONS.md#新实例一次性部署清单新实例新-wal)（新实例、空 WAL，按 §16.4 顺序，每步条款与通过条件）；新增 `deploy/bin/mm-mkpolicy.py`，沿用已审授权，只换部署身份与批准的开始时刻、T、T_g，已进发布白名单。构建只用默认 `live-orders`（`offline-tools` 已不存在）。本机 Zig 交叉构建 x86_64/glibc 2.39 通过（a5da6f69 时 release `6531ea4c…`，glibc 需求上限 2.35）。
- 部署前须维护者确认：旧实例 db2d8a9f 在 T 前停止、无关账切面，经营报告记 NotVerified，以交易所零责任核对与 `wal-verify` 为准；旧实例已消耗亏损额度在旧 WAL 中，不随新 WAL 保留（§16.1「新授权生效前保留已消耗额度」），处理方式由维护者定；经营开始时刻、T、T_g 由维护者给出。

## 审计仍未通过的实际消费者

- M1/K1 条件价格响应 #624 开发中；K2 点队列仍依赖私有 share 且压缩为单点，公共基础规律不足；K3 条件联合点核及真实持时未验收。
- M2/K5–K6：当前 inventory.rs 仍有确定 exit→anchor、借用 incumbent.seconds、return_seconds 门和 P/Eτ 有限期近似，须按最终设计核对真实退出、截断和队列 U。
- M3/K7：#598 共享扫描有进展；#619 修复强制挂单和数量裁剪。仍需核对全部合法价量覆盖、双侧实际命令、赢家预测复用、Keep/Refill 及 P99。
- M0/#409：#621、#622 处理事件线程读取与 Hawkes 证书热点；#623 处理 #408 经营证据。实际持续 CPU、延迟、覆盖、收益均 NotVerified。M4 最小执行校准、M5 资本批准、#411 源码退役及 #408 尚未完成。

负责人每轮只更新此页实际 owner、base→PR、消费者、证据、阻塞、下一操作；历史回执在 #485 和 Git 历史，不新增并行设计。此页不授予部署、发单或资本权限。
