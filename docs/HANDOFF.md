# SOLUSDC R3 交接说明

写于 2026-12-04 03:30 UTC，由负责人线程（协调合并顺序与同版验收）整理，交给用户本地 Claude Code 主会话（原「部署到服务器 SOL币对」）。

## 0. 现状一句话

交接时的 main 为 `04115d0e`。当时的剩余工作见下文。2026-12-04 按远端 `7f5d4786` 复核后，#411 仍开放，当前接管进度与剩余退役项见 [实施状态](IMPLEMENTATION_STATUS.md)。**交接记录中的 Trader 自 12-03 02:30 UTC 停机，持仓 0、无挂单，净财富约 49.68 USDC。当时未部署。**

## 1. 用户硬性规则（必须遵守）

- 全程中文；不用"点头"一词，用"同意吗？/可以吗？"。
- 合并 PR、部署、启动前都先向用户报告并获批（用户已授权：技术选择自己决定，不要问；合并前对照 R3 复审，有问题先修再合；不等 Jacky 评审）。**部署与启动必须获批。**
- 旧代码直接删，不写兼容（旧 WAL/检查点/快照都不兼容）；不写简化版、替身实现、编造常数或配置开关；不重复计算、不留遗留代码。
- 改序列化时版本号取 main+1（当前 STATE_VERSION 175、SNAPSHOT_SCHEMA_VERSION 68、ONLINE_STATS 10、MODEL_SCHEMA 38、CANDIDATE 25、学习检查点 v4、处置律身份 v6、public learner identity v7）。
- 验证：`cargo check --workspace --all-features` 看完整输出和退出码；`cargo test --workspace --all-features`。云容器里需 `env -u HTTPS_PROXY -u https_proxy -u HTTP_PROXY -u http_proxy`，否则 exchange-connectors 两个 REST 测试拒启（本机无此问题）。workspace 当前共 56 个测试。
- 全部做完后新实例、新 WAL 部署一次；新 WAL 不得重置旧实例 `db2d8a9f` 已消耗的亏损额度。不为取证提前部署。
- 用户 12-03：合并前对照 R3 复审，完整实现整个系统，实现完清理所有旧代码和遗留代码。
- 只在远端最新提交上继续，不强推别人的分支；合并用普通 merge。
- 上服务器需在用户 Mac 上操作（SSH 密钥在本机）。

## 2. 已定决定

| 决定 | 内容 | 依据 |
|---|---|---|
| 误差门 | 积分、尾部截断、插值、日历及模型表示等可界近似误差都进入动作差预算，`Â−ε>0` 才下单；无法定号记 `numerical_unresolved`。覆盖 05a05c81 的旧口径 | R3 §7 L164、§11 |
| #410 资本 | 按现行授权完成（50 USDC、5× 逐仓、固定最大亏损与已消耗额度不变）。删除 `minimum_window_fills`（#667）；风险/请求/资本乘子保留，它们是所有者限额的约束价格，`evidence_window_seconds` 是限额测量窗口 | §8 |
| 5 ms | 决策 P99≤5 ms 是工程 SLO 与 #408 验收目标，不是运行时交易门，也不是部署前置门；部署后同版东京实测报告 PASS/FAIL/NotVerified，未达标不能宣称项目完成。部署报告列为已知未达标项由用户决定 | R3 L24、224、269、293、389 |
| 方案来源 | **按 #406–#411 issue 正文（xjackyz 12-04 02:57 UTC 按 031978a5 更新）和 #485 评论 7399545931 执行 P0 A/B/C 与 P1 收尾，不另起设计** | 用户 12-04 03:00 |
| 序贯检验 | #671/#672 的前瞻似然比、Wald/χ²、score 复核只决定模型更新，称"模型比较启发式"，不宣称 anytime-valid（#676，§16.2 已同步） | #409 正文 |
| #564、#396 | 已关闭（逐项核对已被 main 接管 / 研究文档已退役） | #411 |

## 3. 12-03 至 12-04 合入 main 的 PR（时间序）

| PR | 合并提交 | 做了什么 |
|---|---|---|
| #665 | e7e06397 | 冻结 R3 最终合同 docs/FINAL_SYSTEM_DESIGN.md |
| #664 | 205dea4b | K3 参考周期保留拒单区间、修联合触达低估 |
| #659 | 5898d421 | TruncationError 有效上界：\|C\|⁺ 表、精确二项移除、Post 回执耦合界（非独立） |
| #660 | ca6451a5 | 有限期价值改用周期截断律更新方程，删指数持时近似；吸收 #663（首截断点前 Funding、撤单请求误差去重、日历网格准入）；#663 关闭 |
| #638 | 6a72e985 | K8 最小私有执行校准闭环（冻结预测、成熟标签、O(√n) DKW 草图） |
| #668 | 8bda3b2d | 参考求解候选回到自身预算 |
| #666 | bd5008a0 | K3/C8 参考周期按接受与成交的最坏联合律排序（逐周期最坏分配；#407 正文要求声明其 rectangular 放松性质） |
| #669 | e974351c | 误差门按动作差判断、周期尾按结算时钟平移、§17 回归 |
| #667 | d2fbc9cd | #410 删固定成交数样本门 minimum_window_fills |
| #670 | fa8552c4 | #409 §16.3 后台预算按线程 CPU/steal/cgroup 配额自适应 |
| #639 | 087e9cf6 | K7 唯一 Live 价量优化器：前缀边际扫描、Fréchet 拒单上界、§11 状态标签、误差门 |
| #671 | 67c71e20 | #411 退役公共学习固定窗口（minimum_records/holdout_fraction/window_receipts/节奏门）；冷启动拟合即发布，SPRT 下边界否决→Poisson 约化 |
| #672 | f9415d77 | #411 删死代码（CommandFill* 等）、无消费者统计 RescalingStats/CountCalibration、旧检查点兼容；批次计分口径与 Poisson 参照一致 |
| #674 | f78b04d1 | K6 长期限日历：结算时钟末点后 Markov 界、瞬态 Chernoff 界、2 的幂秒缓存；B 组冷启动 t7d 70 s、f30 43.7 s、t1d 46.6 s；删 calendar_ended_by_budget |
| #673 | 031978a5 | K7 稠密续延读、双侧项按行缓存；删 engine.rs 5 个死函数 |
| #675 | 6bb56021 | 续延卷积 bin 和随表发布期预计算，逐位等价；resting P99 107→54 ms、inflight 60→39 ms，RSS +29 MiB |
| #676 | 04115d0e | ExitDepthLaw 成本改为按 m 的和（每侧内存 K²/2→6(K+1)）；序贯检验改称模型比较启发式 |

## 4. 还开着的分支 / PR

- #650（`claude/decision-latency-5ms-f076b2`，非草稿）：决策延迟离线基准，仅作热点定位工具，按 #409 正文"不引入长期模拟/回测/CI"，可留作本地基准或关闭。
- #660 线程（K6，#407 P0 收尾 A + B 的 inventory 部分）：见第 6 节"在途工作"（线程停机时补写）。
- #639 线程（K7，#407 P0 收尾 B/C + #409 P0 折叠/跨 cut）：见第 6 节。

## 5. 剩余阻塞与要做的事（按 issue 正文）

> 2026-12-03 晚更新：第 1 条的方法已改为“对数时间配点 + 事后残差界 + 极值原理外推”，见 `docs/handoff/k6_time_method/FINAL_ALGORITHM.md` 第八节、FINAL_SYSTEM_DESIGN §10、#407 正文 P0 A。下文“按动作差敏感度细化”和“核对 #674 Dobrushin 适用域”两处已被取代。

1. **B 组全 Wait（D≈100–110）**——#407「P0 收尾 A/B」。#660 线程诊断：发布日历每步新增误差 ≈ 截断律误差质量 error.mass × 可达库存值域，error.mass 每节点封顶 1；分项（v=9–37 s）：(2) 表读数误差均值 192、最大 542（队列日历仅 8 节点，reached 0.199、目标 7.5e-4，未细化）；(5) Post 触达耦合 1.4；(1) 0.37、(4) 0.53、(8) 0.08、(3) 0.09。正文方案：
   - 周期结束联合测度 K_ij(ds)，相对更新方程 d_i=η_i+Σ∫d_j(v−s)K_ij(ds)；扩展现有 CycleTruncation 保存后继条件矩 p_ijm、m_ijm，**不得把整行共同平均持时分给所有后继**；
   - 误差用残差 R=η+Kd̂−d̂、e=R+Ke 加正核传播，**删除"全历史偏差振幅作为局部误差默认值"**；按动作差敏感度细化（含队列日历），算量入 #670 预算，到顶记 Unknown；
   - #674 的 Dobrushin/Chernoff 只在实际嵌入核与逐历史条件持时支配成立时可用，需核对；
   - inventory.rs:680–833 point_strip/step_error：带符号后继测度 H_k=Σ_{i>k}Δp_i，误差 ≤Σ|H_k|e_k，替代 Dmax×(reads_a+reads_0)。
2. **经济语义（先于加速）**——#407「P0 收尾 B/C」：
   - **select.rs two_sided_lot（约 2321–2375）把两侧后续成交边际相乘，须证明独立或替换**：κ(q)=2V(q)−V(q−1)−V(q+1)，交叉修正 Σ_iΣ_j P(F_b≥i,F_a≥j)κ(q+i−j)；条件独立时积分 E_Z[T_b T_a]；缺点律时 Fréchet/小运输或严谨放松；
   - Search::errors/advantage（3300–3458）改带符号动作差误差并分类；
   - 候选和基准同一 θ：inf_θ[J_a(θ)−J_0(θ)]，min J_a−max J_0 只作保守放松；#666 rectangular 放松须声明。
3. **决策时延**——#409「P0 收尾」：续延卷积发布期预计算已由 #675 完成；剩：按另一侧成交分布折叠 Ṽ(q)=Σp_k V(q+s_o k)、共享价格行前缀、跨 cut 依赖增量；impact_pmf 随 cut 变的部分实时或精确分解。当前本机 P99 resting 54 ms、inflight 39 ms（4 核开发机，非东京；东京约慢 2–3 倍）。
4. **冷启动参考求解超发布预算**：无挂单场景进不了 decide（#639 线程发现，已转 #660 线程）。
5. **关闭证据**：#407 正文末「最小数学关闭证据」全部回归（条件持时反例；B=0/49.68/1e6 下 .030 vs .010 在 ε=.005/.025；双侧 Bernoulli 反相关/独立/正相关；共同未知 θ；B 组实际误差来源与正/负/未定覆盖）。
6. **#408**：全部合并后重跑十场景基线与 §17 逐行核对（已有 81 行审计：8 通过/47/26，原文在用户 Mac `~/Projects/mm-r3-work/`），在 #485 和 docs/IMPLEMENTATION_STATUS.md 按 owner、base→PR、消费者、误差与性能证据、删除项逐项报告。
7. **部署前报告给用户审批**：源码提交、发布摘要、配置差异、已知 NotVerified/FAIL 项（含时延）；经营开始时刻、T、T_g；旧实例 `db2d8a9f` 已消耗亏损额度的延续方式；东京主机 CPU 额度（steal≈0）。按 docs/OPERATIONS.md「新实例一次性部署清单」：构建并排安装 → 旧实例只读核清零、wal-verify、留档 → 切换发布、预检、fundingInfo → 新实例空目录与策略/配置 → 写启动授权 → 先起 Watchdog 再起 Trader → 只读观察。

## 6. 在途工作（线程停机时的交接要点）

### #660 线程（K6）：草稿 PR #677，分支 `claude/project-thread-wgj794`，头 `a3e89d15`（基于 main 031978a5，未合并；PR 正文有完整交接）
已做：
1. 日历单元求积按后继条件持时：删除共同平均持时/gain_mean/movement；逐后继取质量，读数取弦 + 残差包络，一阶矩在总矩约束下用贪心 LP 求上下界。
2. 删除全历史偏差振幅默认值，改用可达集合窗口范围。
3. inventory 侧新增 `PointValueStrip::signed_error`（Σ|H_k|D_k），待 #639 侧接入（当前一条 dead_code 警告即因此）。
4. 回归：1 s/3 s 交换反例、矩范围、B=0/49.68/1e6 共同水平相消。
验证：check 通过（仅上述 1 条 dead_code 警告），mm-core 35/35。基准：B 组 t7d D 1.017e2→1.048e2，几乎没降；主导是队列日历只有 8 结点未细化（变差 0.199）。
下一步优先级：① 打开 refine 按动作差细化，入 #670 预算，未达标记 Unknown；② kernel 逐后继条件矩；③ advantages 里 law.seconds/slope 用共同时钟；④ amplitude 改局部 holding/gain 界；⑤ #407 A 第 4 条（合法 Wait 初值、首个 Post 独立评估）；⑥ 核对 #674 Dobrushin 适用域；⑦ (5) s_P 耦合界加强相关反例。序列化未改；后续若改取 STATE 176 / SNAPSHOT 69。

### #639 线程（K7）：草稿 PR #678，分支 `claude/project-thread-17a63g`（已合入 #675 之后的 main，未合并；PR 正文有完整步骤）
已做：#407 C(1)——two_sided_lot 不再乘两侧边际，新函数 `joint_lot_bounds` 取 Fréchet 区间两端：κ 同号时为 Monge 精确极值，变号时为声明的矩形放松；branch 新增 upper 输出，贯通到耦合、relaxed_row_bounds 与 single_post；回归：Bernoulli .5 三种耦合、2×2 手对运输多面体全部顶点；FINAL_SYSTEM_DESIGN §11 已同步。无序列化改动，check 0、mm-core 测试全过。
基准（4 核）：resting P50/P99 101/141 ms、inflight 47/72 ms；**同机 main 对照被中断，开销未确认——接手第一步补对照**（main 同期约 54/39 ms P99）。
待做（按序）：(2) Search::errors 接入 #677 的 `PointValueStrip::signed_error`，按时间单元传 ΔP；(3) 同 θ 的 inf_θ[J_a−J_0]，或声明 min−max 放松并记录松弛，回归用 θ+0.02 例子；然后 #409 加速（Ṽ 折叠、行前缀共享、跨 cut 增量）；最后汇报 #485 与 IMPLEMENTATION_STATUS。
本地基准 decision_latency 从未进 workspace；源码已存仓库 `docs/handoff/decision_latency/`（main.rs、learner.rs、guard.sh）。用法：复制到 `crates/mm-core/examples/decision_latency/`（learner.rs 用 `#[path = "../../../exchange-connectors/..."]` 依赖该位置），`cargo build --release -p mm-core --example decision_latency`，在 `guard.sh` 下逐次运行；参数见 main.rs 文件头。按 #409 正文它只作热点定位，不进 CI、不长期保留。**接手后第一步：同机补 main 与 #678 的延迟对照。**

### 两个草稿 PR 的依赖
#678 的 (2) 依赖 #677 的 signed_error：建议先复审合并 #677（注意它与 #675/#676 之后的 main 需合并一次），再让 #678 merge main 后接入。

## 7. 文件位置

- 部署清单：`/mnt/project-files/deploy-readiness/到可部署清单.md`（与本说明同步，含各关状态）
- 十场景基线：`/mnt/project-files/benchmarks/k6-10场景基线-2026-12-03.md`
- 仓库：合同 `docs/FINAL_SYSTEM_DESIGN.md`、进度 `docs/IMPLEMENTATION_STATUS.md`、部署 `docs/OPERATIONS.md`、本说明副本 `docs/HANDOFF.md`
- 协调 issue #485；数学/工程/资本/清理/验收：#407/#409/#410/#411/#408；总合同 #406
- 用户本机审计：`~/Projects/mm-r3-work/`
