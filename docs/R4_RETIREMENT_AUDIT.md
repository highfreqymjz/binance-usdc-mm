# R4 退役对照（#411 逐项；#408 测量索引）

A4 维护，A0 等文件所有者据此核对删除。核对基准：main `367a8808`。未合并的分支：#819 `claude/r4-a6-filter-allocation-v2`。方法：用 `git grep` 统计残留，用 `git log -S` 找到删除提交，再对应到 PR。只列事实；判断由负责人做。

## 旧路径 → R4 路径 → 状态

| 旧路径 | 取代它的 R4 路径 | 状态 |
|---|---|---|
| 普通命令的 REST 发送：Post 用 `POST /fapi/v1/order`，Amend 用 `PUT /fapi/v1/order` | ws-fapi 的 `order.place`、`order.modify`，经济撤单用 `order.cancel`（#821 传输，#829 接管） | 由 #835 删除（`0f34abef`）。`execution.rs` 只剩两条 REST：保护撤单 `DELETE`、处置单 `POST`（reduceOnly）。保留的 REST 还有：Watchdog、deadman（`countdownCancelAll`）、全撤、对账与恢复的读、listenKey，理由见 #835 |
| `ws_command_costs`、`WS_ORDER_PLACE`、`WS_ORDER_MODIFY`、`WsCost::orders`（#814） | Core Attempt 按 `Intent::cost_kind` 和配置的 `command_costs` 准入 | 由 #835 删除，main 上 0 处 |
| `preview_plan` | 实时合法性检查直接读合法域 | 函数由 #806 删除；`binance_account.rs:567` 的测试文档注释里还提到这个名字（A0 的文件，过时引用） |
| `solver_resource_exhausted`（按消息文本给资源拒绝分类） | `ResourceRefusal` 记录，调用方按记录分类 | 由 #815 删除，main 上 0 处 |
| `economic_split`、`residual_row` | 在决策比较点用 `refine::propose` 做残差细化 | 由 #752 删除，main 上 0 处 |
| `evaluate_moments`（旧的成交矩求解器） | 联合生成元计数扩展上的 `fill_forecast` | 由 #754 删除，main 上 0 处 |
| 队列过滤拿 `PUBLIC_IDENTITY_WINDOW` 当固定上界（`execution.rs` 的 `has_room` 和 `pow(2)`） | `QueueFilterBudget { states, work }`，由实测内存和 5 ms 份额给出（#819 准入，#828 测量） | 由 #819 删除这两处，尚未合并。`input.rs` 里的同名常量 256 保留：它是公共源事件身份的去重窗口，不是队列上界；是否也改成实测值，由负责人判断 |
| #808 增量发布 V̂_old + δV（缺陷强迫） | 完整的同一求解器，加 #813 的沿用判据（`RefreshOutcome`） | #808 于 12-10 关闭，从未进 main；理由（净收益约为零或负）见 #808 的最后一条评论 |
| `AffineOperator`（稠密仿射） | 已发布的 continuation，由实时决策直接读取 | 由 #705 删除，main 上 0 处 |
| BiCGSTAB、ILU、Chebyshev、Volterra、Lead-Lag、回测与模拟成交 | 中心化增量均匀化；只做单一市场 | main 上 0 处（R4 收尾之前已删，没有逐项追溯 PR） |
| `CommandIo::in_flight`、`CommandIo::halted`（#829 之后没有消费者） | 无 | 由 #838 删除；`CommandChannel::in_flight` 和 `epoch` 改为只在测试里编译 |

**未覆盖的项。** #411 最终收尾里的「重复 stage」「候选全笛卡尔积分配」「无消费者的预测/诊断」没有具体符号可以 grep，这里没有核对，需由各文件所有者列出。

## #408 目标机测量索引

各项的测量方法和判据见 `OPERATIONS.md`「部署前目标机实测清单」；这里只列每项对应的 `mm-report.py` 字段。

| 测量 | `mm-report.py` 字段 |
|---|---|
| RSS | `runtime.peak_rss_bytes` |
| 单事件延迟 | `runtime.latency.latency_session_apply`、`latency_receive_to_commit`；`runlog.ingress_lag` |
| 决策延迟 P99 | `runtime.latency.latency_decision_cut_to_proposal`（含排队）、`latency_decision_compute`（纯计算） |
| 刷新沿用率 | `runtime.control_renewals.release_refreshes`（`Reused` 占全部刷新的比例） |
| 队列过滤拒绝率 | `learning.trader.queue_filter_refusals`、`queue_filter_refusing_orders`、`queue_filter_states_binding`、`queue_filter_ns_per_entry`（#828 合并后才有） |
| 删失比例 | `learning.censoring` |
| WS 往返 | `runtime.latency.latency_send_to_ack`：ws-fapi 与 REST 混在一起，目前给不出单独的 ws 往返 |
| enclosure 来源 | `runtime.release_reduction.readings[].enclosure` |
