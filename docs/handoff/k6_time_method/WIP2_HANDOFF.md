# K6 日历层 wip2 交接说明（2026-12-04，k6 会话写）

分支 `claude/k6-whole-cycle-wip2`。**单独不能编译**：它依赖一份没有提交的 `kernel.rs` 改动（kernel.rs 归 kernel-colloc，PR #680）。补丁在用户 Mac 上：
- `~/Projects/mm-r3-work/k6-kernel-uncommitted.patch`：只含 kernel.rs（对 main d73adda9 之前的 kernel.rs 干净应用）。
- `~/Projects/mm-r3-work/k6-wip2-with-kernel.patch`：wip2 某一时刻的全量工作副本差异，仅作备份。

本地开发底座 = 本分支 + 上面的 kernel 补丁（`git apply --3way` 后 `git reset -- crates/mm-core/src/control/kernel.rs`，kernel.rs 只留在工作副本）。基准源码在 `docs/handoff/decision_latency/`，复制到 `crates/mm-core/examples/decision_latency/` 后构建；运行必须在 `guard.sh` 和 `~/Projects/mm-r3-work/bench.lock` 下，全机一次一个进程。本会话里 `cargo test` 一直被权限分类器拒绝，只做过 `cargo check` 和 `--tests` 编译；wip2 的测试从未运行过。

## 一、分支里有什么

### kernel 补丁（未提交，待并入 #680）
- `Flight` / `cancel_flight`：把 `truncated_cycle` 里的在途闭包抽成模块级函数，新增应答时间矩 `answered_seconds`、成交时间矩 `filled_seconds`、θ 处的 `window` / `window_mark`。
- `CycleRow` / `CycleLaw` / `cycle_branch` / `ReferenceCycle::law`：由逐手边际（reach/rest）改为周期结束联合律——每个后继的质量 `ended[k]`、一阶矩 `ended_seconds[k]`、各库存持有秒数 `holding[k]`，取自未截断表 W、D、F、R 加撤单应答律；两类变化共享时间矩的松弛 `seconds_slack`；撤单应答律步长的松弛 `FlightSlack` / `flight_fills`。
- `ReferenceCycle` 新增 `post: PostDelay`（Post 回执延迟 E[s_P; accepted] 的上下界）、`unanswered`、`cancel_discretization`。
- `cycle_running_bound`：在应答律保留点上不再加 discretization（thin() 在保留点取原律精确值）；`model_cycle_running_bound` 改为 `pub(crate)`。

### calendar.rs（行号为本分支头）
- 两条读法：
  - 整周期（`evaluate_cycle`，:709）：读窗内没有授权终点时使用。仿射部分用 (p_k, m_k) 精确积分；偏离部分读已发布分段线性值在读窗内的凸包/凹包在平均年龄处的值（`WindowRead`，:552）。**有效性依据是 Jensen：只知均值时凸包下界、凹包上界是精确范围。适用范围仅限不读结点的整周期路径。**
  - 结点截断（`quote_value`，:1868）：起点为授权终点且 t 不超过末结点时使用（`cut`，在 `calendar_values` 主循环里）；或命令律留有"永不应答"份额时全程使用（`whole_cycles`，:468）。质量误差按全部已算时刻的值域定价（#677 评审修复）。
- 误差传播（`ErrorRead` :917、`ErrorEdge` :1030、`error_bounds` :1086）：步内误差 x 满足 x ≤ ρ + Σ_k p_k·U_k(x_k)，U_k 是后继 k 的误差界阶梯函数的最小凹上包在平均年龄处的值（Jensen）。上解由 z ≥ 1 + W z 的残差认证；每个状态的自环方程用牛顿法解。**同样只适用于整周期路径。**
- 局部残差来源 `SOURCE_NAMES`（:660–672）：求积、两类变化共享时间矩、对等待排序、Post 延迟、读窗外尾部、结算后成交、步内插值、步的预测、舍入、撤单应答律步长（成交/资金/时间三项）。
- 步长自适应、单遍预测、已发布结点按 `step_seconds` 间距稀疏化（主循环 :1252 起）。
- 输出 `advantages`：每个报价状态在时钟处相对"在同一随机时长里等待"的优势及其误差（同一条件时钟）。

### inventory.rs
- `finite_horizon_values`（:1506）：`CycleWindow`（:1581）由模型周期尾界（`ValueWindows::cycle_tail`，engine.rs 提供）算出；日历用参考策略已发布的分配（`published_allocations`，与长期线同一个核）。
- `evaluate`（:2477）：递推从读窗下方的结算起步且所有周期都有结束读数时，不再请求队列日历（`from_settlement`，:2496）。
- `advantages`（:2577）：改为同一条件时钟的形式；日历给了就用日历的，否则用时钟处的线性化；报价是否保留仍按点估计的符号判，误差内的只统计并打印（未定数）。
- `far_test`（:1690）：尾界加 Markov 上限（最长平均周期 / v，:1807）。
- 日历带上振幅日志（"inventory calendar band…"）。

### transient.rs
- 报价闭类的 Dobrushin 支已删除（收缩系数恒为 1）；Chernoff 支撑网格向短时间加密。

### engine.rs
- `cycle_tail` 闭包接入 `ValueWindows`。

## 二、实测（B 组 t7d paired，本机 M5，冷启动；273 报价常返策略）
- 递推从结算 593490 s 起到 now，11660 步、步长 0.97 s、读窗 74.3 s，日历约 31 s，冷启动参考求解 47–48 s（main 为 21.5 s）。
- 值到平坦：报价状态读窗内偏差极差 3.0e-3（128 s）→ 3.2e-4（512 s）→ 2.8e-5（1024 s）→ 2.3e-5（之后不变）。
- 误差界：起点为跨度 S=1.26 时到 now 为 1.84；起点人为置 0 时，1024 s 处 0.17，到 now 0.60（每秒约涨 4.2e-5）。
- 每次求值局部残差均值：撤单应答律步长——可移动成交 4.94e-5、其资金 2.20e-5、时间 4.4e-7；其余：求积 2.9e-7、Post 延迟 2.1e-7、步内插值 3.4e-7、结算后成交 3.4e-7、共享时间矩 1.0e-7、尾部 9e-11。
- 对照：main 现结点日历同一策略同一时刻带上振幅 0.42、最大值误差 139。

## 三、负责人已定的口径（照此做，不要另起）
1. 撤单应答律的 DKW 带是统计不确定性：不进日历数值残差，改记入参考投影误差 ε_a，按灵敏度一次算出。**"移走这一项"和"灵敏度计算"必须同一个 PR 完成，不许先删后补**；在那之前 `CANCEL_STEPS` / `CANCEL_MONEY` / `CANCEL_SECONDS` 保持计入数值残差。取中点（方向 2）不做。
2. 远端外推用极值原理：远端 V − g t − b(q) 落在带上 [min(d̂ − e), max(d̂ + e)] 之内；发布常数取中点，绝对误差 = 带上误差 + 振幅/2 + 尾。
3. 跟踪和发布的是类内相对误差（模去类内公共常数）：授权终点起点相对误差为 0；结算边界起点相对误差 = 下一段已发布的带上宽度的一半，加精确的 Funding 跳变，不是跨度 S；逐段相加。目标单段 ≲ 3e-5（7 天最多 21 段，合计低于 7.5e-4）。
4. 到不了精度的时刻如实记 numerical_unresolved，不退到 unknown_constants。
5. 报价闭类 Dobrushin 支删除；永久 Wait 吸收支和 Chernoff/Markov 尾保留。
6. 现结点日历上不实现"停算并发布仿射值"；只在整周期路径上做。
7. `claude/k6-calendar-layer`（草稿 PR）不单独合并。

## 四、没做的（按顺序）
1. **(a) 类内相对误差框架与外推**：现在 `error_bounds` 跟踪的是绝对误差上确界，起点误差来自 `CalendarStart::errors` / `below` / `hull`（inventory.rs `far_test` 里 `carried`、`below`、`hull`、`FarValues.bound` 三处仍用收缩界，报价闭类现在得到的是 S）。要改成：按闭类跟踪相对宽度；带上平坦（振幅 + 误差低于精度）后停算并发布仿射值；结算处带入上一段带宽加 Funding 跳变；Funding 响应只算一次。
2. 平坦后约 3e-7/s 的恒定斜率没有定位。先核对日历用的 Σ_k `ended_seconds` 与 SMDP 的 τ（`ReviewLaw::seconds`）、Post 延迟的中点修正（`POST_DELAY`，日历加了、SMDP 没加）是否同一口径。
3. 分部求和定价（FINAL_ALGORITHM 第三节）用于结点截断路径：等 #680 的 `CalendarTables::error(x)`。
4. 参考侧改读 #680 的极限表（`whole(x)`）；`row_step` / `lot_after` 还没有极限表版本，SMDP 的逐行分解依赖它们（kernel `reference_cycle` → `cycle_branch` → `CycleRow`；inventory.rs 只读 `rows`）。口径待负责人定。
5. 在途窗口表 K_τ 与逐点口径在 300 ms 处差 5.8e-2，没有误差界；第二节里撤单步长两项所乘的 K 含这块未计量。
6. 129 报价策略（最终策略）在 wip2 上没有量到：新的优势判定下 273 个报价没有被退回 Wait。
7. wip2 新增和改写的测试（`calendar.rs` 末尾三条、kernel 补丁里两条）只编译过，没有运行过。
8. `docs/FINAL_SYSTEM_DESIGN.md` 对应章节还没有按 wip2 的实现同步。
