# K6 日历层（claude/k6-calendar-time-method）交接说明（2026-12-04）

底座：`claude/k6-kernel-joint-law` bd6515bb（kernel.rs 一行没改）合并 `claude/k6-whole-cycle-wip2`。合同以 main f7b3936c 的 R3 为准。

## 已提交
- 8f3d7074 底座能编译：补 `CycleTruncation` 的 `ended_error` / `running_error`。
- 51464eed **第 6 项**：SMDP 的周期时长和奖励计入 Post 应答延迟 s_P，与日历同一个估计。原先日历计入 s_P、SMDP 没计，g t + b 不是日历自己的直线，d 以恒定斜率漂移。
- ca9218cb **第 3 项**：结点截断路径按分部求和定价。每个后继在每个结点的累积质量半宽 `ended_error[k]`，乘以读数在相邻两格上的振幅；末结点乘值域；读表以外的质量误差用 `mass_without_reads`。
- 3d8ab1dc **R3 §9 逐后继持时矩**：`ReviewLaw::successor_seconds`（M_ij），多链 b 解 (I−P)b = r − Mg；score 用 r + Pb − Mg。快照版本 68→69。
- d54cbebd 撤回 3d8ab1dc 里「从结算起步时强解队列日历」那一半（见下文实测）。
- 4bb0acf3 **R3 §9 线性误差认证**：M-矩阵超解 Aw ≥ 1，含舍入；类增益商与增益经 M 的传播计入；新增 `Solution::gain_error`。删除一次残差校正加条件数的估计。
- 98007849 方案 A 设计：`MARKET_CORRECTION_DESIGN.md`。

## B 组实测（t7d paired，冷启动，本机）

| 版本 | 结算响应带 | 远端界 | 值误差（读窗） | 决策 | 参考求解 / RSS |
|---|---|---|---|---|---|
| 51464eed+ca9218cb | 75 s 后宽 0.188（目标 2.3e-6），振幅 0.0197 | 1.304（平凡界 S，无终端带） | 1.70 | Baseline（跨闭类无有限期常数） | 36.3 s / 194 MiB |
| 加强解日历（已撤回） | 两条带都 Unknown：0 s 步上「读进步内的质量不收缩」 | — | — | 全 Wait | 75 s / 781 MiB |
| 诊断：撤单三项残差置零（不提交） | 74 s 后宽 0.084 | 1.29 | — | Baseline | 233 s / 685 MiB（同时有别的编译在抢 CPU） |

- 第 6 项核对：line 的 defect 从 wip2 的非零值降到 5.4e-16；有限期斜率 2.352377e-5/s 与增益相同。
- 每次求值局部残差均值（51464eed+ca9218cb）：
  - 撤单应答律步长：成交 3.6e-5、资金 2.2e-5、时间 4.4e-7；
  - Post 延迟 6.2e-7；
  - 其余各项都在 3.4e-7 以下。
- 诊断结论：撤单三项置零后带宽只减半。这时局部残差 1.6e-6，但 74 s 后宽度仍为 0.084。可见主导项不是局部残差，而是误差传播本身。候选有三处：
  - `History::band` 用的 `intervals`（每步区间界）；
  - 整周期读数在类边界处的 `spread`：−136 报价与 −137 永久 Wait 的值差 139.6，与 SMDP 增益差一致，是真实的；
  - `error_bounds` 的 z。
  这三处要逐项打印才能定位。

## 未完成（按优先级）
1. 定位带宽 0.08 的主导项（上一节）。
2. 终端处置响应需要截断周期。带截断时整周期递推在 0 s 步上失败，要查清 0 s 步从哪来（截断节点与结算时刻重合？）。
3. R3 §10 远端外推：要认证首次穿越越界概率 p_over，并在日历递推中作为同一更新方程的有界解；现在只有逐周期尾残差累计（`Band::tail`）。
4. R3 §10 严格残差认证：Jensen 凹包上解（z ≥ 1 + W z）属于有证正性超解，要写清常数和适用域；经验估计和严格证书分开发布。
5. 撤单应答律离散：等内核/Learner 把 discretization 拆成 thinning 与 resolution 后，日历只计 thinning。
6. `largest_projection_error` 改为 ReferenceDrift：等 k7 删掉 select.rs 的读取。
7. engine.rs 的 `calendar_cell_target` / `calendar_cells_reached`：#680 合并、变基后按新内核含义改。
8. 变基到合入 #680 和联合律之后的 main。
9. 测试只编译（`cargo check --tests`），没有运行。

## 续：合入联合律 860dca0e（含 #680）和 engine 日历阶段分支后（头 5e5185ae）
- 合并：只有 engine.rs 和 inventory.rs 冲突，两边都保留（wip2 的 allocations、整周期读法，加上阶段计划）。kernel.rs 未改。快照版本 69（main + 1）。
- B 组 t7d paired，冷启动 + 续期一次：
  - 结算响应的带：75 s 后宽 0.189，未解决；
  - 远端仍是平凡界 1.30；
  - 读窗内值误差 1.70；
  - 参考求解冷启动 46.0 s、续期 51.8 s，峰值 RSS 196 → 218 MiB；
  - 决策 Baseline。
- 中间一次求值（报价更少的策略）的带宽是 1.1e-14，读窗值误差 2.6e-2，可用来对比，定位哪些报价状态撑宽了带。
- 「0 s 步」排查：内核确认 `unanswered` / `post.never` 与有没有日历无关；日历层读的是 `truncated[h].seconds`，下标与 `nodes[h]` 对齐。两次运行 `whole_cycles` 都为真，走的都是整周期路径。剩下的嫌疑是步长减半：某一步残差过大时步长一路减半，可减到毫秒以下。下次跑要打印每次减半的步长和触发减半的残差来源。
