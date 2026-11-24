# 实施状态与差距

## 2026-11-22 集成工作区对照

设计基线为 `bddf383f`（#259）。当前近期代码包括 `4297f572`（发布有限配对续值、Learner 校验恢复）与 `ec1d5c0`（#260，真实配置入口 fail-closed）。**源码变更不追认之前东京 Shadow 的失败为成功。** 原始运行证据仍以对应 SHA 为准；[配置与证据真值账](CONFIG_AND_EVIDENCE_TRUTH.md)是当前静态真假与验收阻断的入口。

|阶段|本地实现|仍影响 Shadow 或维护的问题|
|---|---|---|
|D0–D2|外部 Learner 从已提交 WAL 预热。重放回执携带真实记录哈希。Trader 在配置 WAL 消费者时按秒推进公共预热水位。窗口和订单证据使用相同 WAL 切点时共享同一个 Core 状态。v3 检查点共享该状态，在线 Hawkes 过滤器引用同一切点的工件哈希。恢复时核对序号、链哈希与模型身份，可迁移 v1、v2 检查点。Learner 在拟合前保存请求切点，将冻结的窗口交给单个拟合线程，主循环继续消费公共水位。直到结果落盘才推进恢复检查点，期间重启可从原切点重做尚待处理的请求。冻结订单证据与写检查点的耗时仍计入主循环。|窗口和自身订单证据的检查点保存段号与字节偏移。Trader 按已同步快照中较慢的游标限制归档，并核对后继记录的链哈希与序号。缺少可核对的游标时保留 WAL。目标 Linux 仍需记录积压追平、盘占用、服务权限及 OOM 恢复。|
|D3–D4|Learner 构建的 Release 可携带已验证的空仓、无在途订单续值系数。Trader 跨事件复用可达模式集合和收益率边界，逐次检查后验、剩余期限与非爆炸条件。|固定处置 g 的有限状态闭包可随 Release 发布逐状态的增量财富区间。Trader 加载时重算核对，事件路径按规范化后的完整状态查询。从非平仓种子的同核图中最多选择八个完整后验，逐个在归零累计财富后求解并发布有界续值。窗口终点之后精确命中时可复用，其他持仓和未决订单仍需按当前后验求解。待完成这些状态的可复用边界、局部精化和目标 Linux 运行记录。|
|D5|Trader 核对候选 Release 内的训练摘要与校准版本，WAL 切点使用最后一条已提交记录的序号和哈希。|外部学习模式下 Learner 从持久原始先验重过滤，归档为该先验保留后续 WAL。Learner 在原始先验记录通过校验时保存其段号和字节偏移，后续候选从该位置读取并核对后继链。旧检查点继续按已有序号和哈希定位。Trader 按请求身份、水位、风险资源和投影核对评分结果，并追平最后一段记录。评分恢复点持久化候选身份、已验证的后验、同一水位的 Core 状态及 WAL 位置。匹配的后续评分按增量记录恢复，恢复点不可用时回到原始先验。旧提案失效、在途订单与资源守恒仍需同次升级和恢复记录。|
|D6|连接器比对账户与绑定费率，状态和 QVI 入口可接受有效的有符号 Maker 费率。|实时与历史成交统一保留结算币种有符号费用及精确舍入残差。币种不匹配或精度无法表示时保留成交，费用待核账。Funding、退出和实际核账仍缺同周期证据。|
|D7–D8|当前集成改动通过锁定依赖的离线全特性编译。|目标 Linux 上连续后验、QVI、重放、P99.9、RSS、积压和 `Send=0` 待取证。真实订单与净财富验证另需授权。|

### 本地行情回放与计算路径

Learner 恢复在线 Hawkes 记忆时核对固定参数、时钟、统计水位与 WAL 切点、衰减基和特征。模型切换或退役的 WAL 记录会立即结束旧工件的在线统计，即使到下一个检查点都没有公共成交。预热期间复用当前工件的物理参数引用。拟合和候选评分共用分阶段文件，因此两项后台任务串行调度，主循环仍可消费 WAL。真实候选经过评分、激活、重启的连续记录仍待取得。

2024-01-15 的 BTCUSDC 官方 aggTrades 文件包含 43,400 条成交记录。冻结公共 Hawkes 参数后，用在线过滤器回放 86,400 秒。按中午切分保存完整统计和记忆，恢复与连续计算的终态 SHA-256 一致。下午的占用概率评分使用上午拟合的模型，留出段 NLL 为 137297.074018。联合 Bayesian 的运行验收仍需要相同发布、原始先验与连续的 Core WAL。[回放输出](evidence/2026-11-22-public-hawkes-recovery.json)

外部 Learner 用独立工作线程处理历史评分，WAL 主循环继续消费。带仓或有在途订单的局部 QVI 在业务窗口末端以后，可按绝对时间和完整规范化后验复用同一不可变 Release 已求得的价值、误差和路径风险。命中率和带仓决策延迟需要从真实联合后验测量。

## 2026-11-24 动态核、账户政策与参数来源（`feat/dynamic-kernel`；CodePresent，Runtime NotVerified）

依据 Jacky 在 #mm-status 2026-11-24 的三篇审查和 16:28 的固定 5× 合同。只做了 `cargo check` 和 Linux 交叉编译，未部署。

|项|实现|仍缺|
|---|---|---|
|动态物理核|Release 带生成配方；滤波和求解触及边界时按配方编译那些行（`Artifact::extend_frontier`），证据步在状态转移内扩展，决策记 `ExtendContinuous` 后重解；扩展保留发布身份和核版本；重过滤安装扩展后的发布|可重算行的淘汰；扩展时的整体校验耗时需实测；真实到达新状态的现场验收|
|账户政策|合同唯一的 `account_policy`（5×、逐仓、单向、关闭自动追加），保证金率由它派生；账户核对改为严格相等|Real 下的现场核对|
|数量域|从种子状态已核账的账户快照推出，与授权上限取交集；公开 Shadow 只取最小合法订单；域为空时无 Post 动作、继续学习；宽域按动作预算取两端和二分点，未搜索部分随决策报告|决策时按实时余额的增量搜索|
|盘口参数|`queue_level_lots`、`depth_ahead_lots`、`post_offsets` 都由种子盘口实测或推出，生命周期拒绝手填|队列位置作为在线状态坐标|
|律的来源|`LawProvenance`（fitted / not_identified），全零哈希被拒绝；未识别律阻止新增风险；逆向选择位移取公开触及成交 markout 下界；Reduce 律由盘口可见深度推出|自身订单拟合；`levels`、`maximum_commands` 的稀疏命令表示；复核时间、盘口占比、漂移界|
|首达与预测|首达结果数量由求解器的结果预算管理；订单预测每步按整个当前测度重算强度界|Uniformization / CTMC 解析传播；按价值精化的资源预算|

## 当前权威交付与仍待验收

- **独立 Learner（CodePresent）**：已有 `learner-evidence` 常驻进程入口、精确 Core WAL 游标/检查点、候选生成与重过滤、在线 Hawkes 固定律统计的状态恢复校验。Trader 仍有协调线程，`model-build` 仍是独立短命构建进程。**目标 Linux 双进程 systemd/ACL/cgroup/OOM 还未验收**。
- **联合 QVI 续值（CodePresent）**：已发布可重算的 fixed-disposal 与 flat 区间、同一不可变 Release 的有界后缀缓存；`4297f572` 可从非平仓种子图选取至多 **8 个完整后验**，独立归零累计财富后求解，发布 `paired_continuation_v1` 并按完整身份精确匹配。**不等于任意带仓/未决订单的通用价值证书、真实命中率或 P99.9**。
- **手续费（CodePresent）**：旧的 `maker_fee_millibp==0` 硬门槛已移除。入口检查已绑定的有符号费率表，成交携带精确剩余费用与币种待核账处理；**真实账户 Funding、退出、完整库存周期未验收**。
- **正式生命周期配置（CodePresent；Runtime NotVerified）**：`#260` 把公开无发送评估的 Core T 与模型 T 对齐，并拒绝 `PLACEHOLDER` 资本/库存及 `joint.reduce=null` 的完整生成式退出；这些是正确的前置拒绝，不是已经提供真实资本参数或 Reduce IOC Law。
- **历史数值实验（LocalExecuted）**：2024-01-15 BTCUSDC 官方 aggTrades 留出 12 小时，冻结公共 Hawkes 占用 NLL `137297.0740178043`，同桶 Poisson `155441.1501084276`。同一序列的 `OnlineFilter` 中途序列化恢复与不中断终态一致。**没有重测 2026 生产联合 ModelRelease、自身订单执行或 net PnL**。
- **公共数据 Shadow 与公共市场学习器（TargetLinuxVerified：公共侧已达）**：东京主机上公开采集（S0/S1）与独立 `learner-evidence` 公共学习的七项验收通过（顺序消费、带来源的 Hawkes 估计、前瞻评分、挑战者再评估、kill 后不重不漏、kill/OOM 不影响 Trader、不作经济结论），记录见 `docs/evidence/2026-11-23-tokyo-public-shadow.md`。这不含模型安装、QVI 决策或任何自身成交/收益资格。
- **联合 QVI Shadow（TargetLinuxVerified：未达）**：此前东京诊断模型安装后 8 秒内退役，没有 ObservedPrior/QVI。当前双核心没有最新同 SHA 连续 Active/QVI、完整 WAL replay、RSS/P99.9/中断/OOM 的目标机证据。Maker Real 资格保持 NotVerified。

如需旧版本逐文件描述，可查看 Git 历史中的 `#259` 状态或 `docs/evidence/` 的原始记录。**不再在“当前实施状态”保留费率为零、独立 Learner 不存在、跨事件 continuation 全无等已失效的旧表格；没有证据时按 Unknown 拒绝新增风险。**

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

在线 Hawkes 统计 v2 对具有相同交易所时刻的分包使用第一次更新前的强度。旧统计在新观测区间重新累计，历史证据保留。2024-01-15 公共成交回放在中午恢复后，将同一毫秒内的两侧观测分开送入过滤器，终态与整批处理一致。[逐包回放记录](evidence/2026-11-22-public-hawkes-ties-v2.json)

带仓配对续值沿求解器记录的动作传播风险。即使两个动作的财富值相等，风险仍跟随该值实际采用的动作。旧 Release 若携带与该路径不符的风险区间，加载校验会拒绝，须从原输入重建。Shadow 的 `decision_work` 分别记录当前决策、发布表、跨决策缓存的命中次数，以及求解额度耗尽后的未命中次数。带仓命中率和耗时仍需同次真实运行记录。
