# 实施状态与差距

草稿基线为 `87ba63e6c9be`。本表核对 2026-11-20 本地 `main`（HEAD `df8d431d208f3f701ed3912981aedecf006d5be4`）的工作树，包括未提交的联合核与控制器工作。当前连续决策重放版本为 65，在线策略版本为 v44；旧版本 WAL 中的连续 proposal 不能直接按当前版本重放，恢复兼容尚未验证。系统级判断与后续优先级见[架构复盘](ARCHITECTURE_REVIEW_20261120.md)。它记录源码能提供的证据。运行资格按具体发布、数据、账户及委托登记。实施目标见[交付路线](IMPLEMENTATION_ROADMAP.md)。

|代码位置|已有能力|走通闭环还需证明什么|
|---|---|---|
|`learning.rs`、`learning_store.rs`|`ContinuousDecision` 与 `ContinuousAssessment` 已分别保存 proposal，含 delivered 边界。另有冻结 predictor、待成熟 Markout 及按水位持久化恢复。|把有订单和无指令的决策都与事前候选、基准和理由对齐，逐笔核对遗漏率。|
|`action_evidence.rs` 及 `dispatch.rs`|从 WAL 导出实际尝试、回报、来源、成交和删失。`score` 消费资格计划。|核查有效期、真实动作覆盖、部分成交及撤单生效的不确定性。单一精确状态哈希的重复覆盖可能稀少，外推前需预声明统计分层和识别假设。|
|`joint/adverse_selection.rs`、`joint/compile.rs`|发布把校准后的 mark 位移编入物理事件。冻结动作预测沿同一事件行记录成交量、期末 mark 和库存。|目标账户上校准冲击对条件 Markout 和有仓动作排序的时间外改善待验证。|
|`joint/latency.rs`、`joint/fitting.rs`|可拟合延迟 hazard、市场事件及连续参数。|按实际下单/撤单/确认与接收时钟验证，有数据的延迟分量单独计量。|
|`release_calibration.rs`、`learning_report.rs`|发布校准消费行动作用域和资格材料；报告复用 Core 账务与来源范围内的 Fill。|为报告与发布共用成熟样本导出和版本水位。现有 Markout 以通知接收时钟为起点，使用同一时钟批次内窗口成熟后首条公共 mark。若研究成交时刻 Markout，应记录成交时间区间与基准偏差。完整账户 Funding、资本进出与最终处置需额外对账。|
|`joint/hawkes.rs`、`queue_lift.rs`、`belief_qvi`|联合核保存记忆、队列、命令、隐藏执行与观测。批准模型内的后验可随事件更新；模型重拟合仍走离线发布。|目标账户自身订单的 Fill–价格结果与时段漂移要用真实样本检验，并验证 ModelRelease 与 continuation value 匹配。|
|`belief_qvi/evolution.rs`、`cme_fsp/coupled_clock.rs`|静默或适用的无观测传播有 `CoupledClockFsp` 分支。两态单向吸收、同常数漂移与对角加性扩散时，强度可依赖价格，联合子测度保留遗漏预算。|正强度外部 Sweep、双向切换、状态依赖扩散与一般 Hybrid Cubature 仍缺该证书。真实带单 Sweep 的财富与风险需要冻结发布重放。[支持域、成本与反例](COUPLED_CLOCK_ACCEPTANCE.md)|
|`joint/wealth.rs`、`qvi_runtime/continuation_bound.rs`|同路径财富随部分成交、在途命令和库存继续到固定终点与发布处置策略，返回所选策略的风险。|真实费用、资金费率及退出成本仍需和带仓库存周期对账。|
|`qvi_runtime/window.rs`、`qvi_runtime.rs`、`belief_qvi/projection.rs`|Shadow 和生产 Maker 评价使用同一固定 `T/g` 的稀疏 QVI，比较绑定实际 Core 前缀的 Keep、Cancel、Reduce、Post、Amend 和复核间隔。报告逐候选净财富差、表示后验下的数值区间、传播过滤误差后的区间、配对校准及独立风险资格。风险诊断复用同一张 Bellman 图，逐候选汇总预测路径的越界区间。未处置数值切口保留可能越界的质量。首轮优先估值保护动作，剩余容量在价量候选和较短复核间隔间交错分配。硬无发送 Shadow 在基准和候选的实际前缀可行时，可按已校准或条件模型财富差的正下界选择动作与复核时刻。模型选择与独立发送资格同时记录。保护已触发时，优先采用可执行的撤单或减仓基准；若只剩无指令复核，报告保留未履行的保护义务。冻结续策在新决策边界撤回旧决策未发送的 Maker，继续跟踪已尝试命令的物理义务。已结清且路径财富不变的平坦域复用零增量续值。主图的未结切口可使用一次独立有界续策求解，在 T 前依照同一无新增风险续策，到 T 切换到固定 g。图内风险诊断消费主图和续策子图保留的概率界。已验证的因果前缀越界为所有续策提供正的风险下界，并阻止新增风险。|已知复核边界的命令尝试为条件预测。决策到真实尝试、选择偏差、退出尾部以及同策略全程路径风险仍需冻结发布的证据。已有评分缺少因果覆盖，无法签发配对净财富证据。风险报告摘要仅可用于审计。发送需要独立验证同策略的完整风险路径。|
|`release_builder.rs::resolve_sizing`、`joint/parametric.rs`|保留参考标记下的合法 lot 区间。发布保留有限 Maker 种子、实际执行种子和已识别 Reduce 所需量。Maker 计划覆盖单目标和显式替换。在线按实际价格筛合法 lots，并按实际动作依赖关系分组，从实时数量区间的中点开始交错搜索支持的候选。撤后重挂和先挂后撤各自细分数量域。若已评 Maker 的模型财富下界超过已评保护基准的上界，剩余评估优先尝试邻近价量。未评候选仍保留未知上界。单动作预测直接绑定指定动作。|发布仍构建必要的可达执行闭包。执行目录外的整数 lot 和价格缺同核转移律。遗漏单元的财富上界与全域最优性保持 Unknown。|
|`engine.rs`、账务、WAL、协议与 watchdog|具备单写者、真实 FSM、持久化和保护路径。|用指定版本验证失联、在途成交、撤单未确认、请求预算、恢复和撤险，最终检查由 Core 执行。|

**证据状态。** Shadow 与生产窗口共享配对评价。离线 WAL 将事前冻结的候选、基准和数值差值连接到固定 `T` 后完成核账的平仓周期净现金。发布报告的 `paired_wealth_coverage` 分别记录两侧的现金范围、未完整尝试、保护接管和未完成周期。两侧都有结果不等于已识别反事实；缺少选择机制、适用域与尾部界时，不签发统计资格。同策略完整路径风险仍缺独立验证。真实 Shadow 的端到端决策保持 `NotVerified`。Real 发送仍由独立授权与 Core 门禁控制。见[真实 Shadow 基线](evidence/2026-11-20-binance-shadow-baseline.md)和[数学验收](MATHEMATICAL_ACCEPTANCE.md)。


## 冻结动作的 Fill–Markout、继续价值与证据

从指定 Core WAL 前缀只读重放，在相同后验、绝对终点 `terminal_time_ns` 和处置策略 `exit_policy_identity` 下，传入该发布实际绑定的 Post、Keep、Cancel、Reduce 动作 ID。工具自动加入发布基准。示例中的变量指向本机文件和该发布的实际 ID。

```sh
cargo run --locked --offline -p exchange-connectors --no-default-features \
  --features offline-tools --bin exchange-offline -- --venue binance --symbol BTCUSDC \
  forecast-order-action --core-wal "$WAL" --sequence "$SEQ" --chain-hash "$HASH" \
  --action "$POST" --action "$KEEP" --action "$CANCEL" --action "$REDUCE" \
  --horizon-ns "$HORIZON_NS" --action-evidence "$EVIDENCE"
```

| 输出 | 读法 |
|---|---|
| `forecast.outcome` | 固定该动作的流直到决策后 `h`，对通知取边缘分布。`plan` 保存 Core 在该水位绑定的实际命令、数量和价格。`withdrawn_commands` 记录复核时放弃的旧 Maker 意图。`assumed_attempts` 记录当前可尝试的命令。`held_commands` 记录仍待依赖确认的命令，此时固定动作窗的预测需要后续发送日程。交易所生效、排队和成交沿物理核传播。 |
| `predictions` 与 `cells` | 每个订单世代给出窗内至少一次成交的概率。条件价格变化为期末 mark 减决策时可见 mark，条件 Markout 为方向乘以期末 mark 减路径成交均价，两者都以 ticks 计。零成交概率对应 `null`。同一个 cell 中的订单共享概率、成交量、首次成交与撤单生效的网格时间、价格、库存和财富。 |
| `stage` 与 `continuation` | `stage` 描述持有该动作到 `h` 的路径。`review_seconds` 取自该发布的根动作复核计划。改变 Markout 观测期限只改变固定动作窗。`continuation` 描述同一绑定动作持有至首个可见事件、复核或 `T` 后，按可见信息选续策，最终按 `g` 处置。`modeled_value_minus_baseline` 比较含动作重置的最终财富。只有双方都有数值界时才报告差值区间。前缀 Markout 仅作诊断，财富取自核账务。 |
| `own_fill_support` | 可选的 `--action-evidence` 按同一条 WAL 的前缀重新验证。`own_sample` 给出匹配的事实决策序号，当前直接匹配域为立即尝试的单一 Post 和指定成熟期。`extrapolation_required` 表示同族有样本、当前条件需外推，`unidentified` 表示缺可用识别依据。省略证据文件时按未识别展示。 |

模型回归中的两笔同价买单均挂在 100 ticks。250 ms 内，无成交、只成交前单、两单同时成交三种结局的模型概率分别为 3/4、1/8、1/8。两笔单的成交条件 Markout 分别为 −4、−6 ticks。库存回归另覆盖部分成交后跨复核、静默时共享一个续策、持仓跨绝对 `T` 以及六类风险边界。该组数字是确定性回归的期望值。

真实公共报价评价覆盖 BTCUSDC 一个历史日的 29,912 个留出价格方向。同一天下午 43,200,000 个毫秒内，使用生产 Hawkes 记忆与积分强度的独立冻结公共成交模型总 NLL 为 137,297.074，恒强度 Poisson 为 155,441.150。两项评价的来源、切分与复核命令见[公共市场评价](evidence/2026-11-20-p2-public-book.md)。当前路径预测 `numerical_error_upper` 为空，网格或分支超预算返回不可用。目标账户的成交时刻后固定时长 Markout、已批准发布的动作优劣和带仓真实退出成本仍待对应的私有流水及发布重放。


私有样本的 `p2-order-forecast-coverage-v2` 输出包含逐笔交易 ID、首次私有通知接收时间、数量、成交价和成交入账 WAL 序号。`observed_post_outcomes` 以预测期内可归因的已通知成交量计算 VWAP，并记录公共 mark 的实际接收时间。成熟 mark 恰好落在期限终点时才提供该终点的 Markout。每笔成交的物理时刻处于本地尝试与首次通知之间，迟到或未到的通知会使已观测成交量成为下界。`cohort_fill_support` 记录同类动作样本。顶层 `own_fill_support` 还核对联合后验、终点、资源、执行与观测状态，只有这些状态也相同才给出 `own_sample`。同类订单状态不同，当前预测记为 `extrapolation_required`。

提供 `--raw-evidence-wal "$RAW_WAL"` 时，离线工具按 Core 已记录的私有帧 SHA-256、通知接收时间、合约和 trade ID 关联原始消息。`venue_execution_ms` 取原始成交时间，`venue_event_ms` 取消息事件时间，两者单位均为交易所 Unix 毫秒。`receive_ns` 保留本地单调时钟。缺少匹配的原文时交易所时间返回 `null`。

Core 入口的确定性回归使用一笔已部分成交的卖单和一手库存。Keep 125 ms 后阶段累计财富为 12.25 模型货币单位，按同一绝对终点与既定处置策略计算的最终财富估计为 7。测试同时核对订单世代、期末库存、窗内成交概率和调用前后的 Core 状态指纹。

逐笔延迟同时给出 `attempt_to_match_ns` 与 `match_to_notification_ns`。具备原始成交消息和当时有效的服务器时钟证据时，按交易所毫秒精度与本地尝试、通知的先后顺序取交集。仅有本地证据时，两项各自的可行区间均为零至尝试到通知的实测时长，二者之和等于该时长。相互矛盾的时钟证据会导致该次核验报错。

生成发布把下一次缺少现金流模型的 Funding 结算时刻写入处置合同并绑定策略身份。数值窗口结束时，如固定处置策略仍可能带仓等待随机回报，等待时间就可能跨越该结算时刻，此域的退出续值返回不可用。已平仓且已清除订单和待交付事实的状态，后续处置增量为零。

固定处置值的现金流回归覆盖每秒 −2、结算一次 −4、平均等待一秒的状态，继续价值为 −6。处置期间 mark 保持不变的有限域支持该续值。处置事件移动 mark 时，有限尾部计算拒绝遗漏持仓重估项。缺失的物理路径风险历史保留为未知。原始 Journal 回归覆盖交易身份、原文字节和接收时刻的匹配，缺包时保留完整因果区间，账户矛盾时拒绝关联。同一合法带仓 Core/WAL 切点的 Post、Keep、Cancel、Reduce 四动作联合验收仍待完成。目标账户真实样本的资格仍为 `NotVerified`。
