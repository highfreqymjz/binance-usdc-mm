# 实施状态

已部署基线 d11c9b1c，后续改动以 Git 及生产清单为准。生产资格 **NotVerified**。仅一条普通报价路径，见[实现合同](QUOTE_IMPLEMENTATION.md)和[调用链](CALL_PATHS.md)。已部署 STATE 239、MODEL 75、SNAPSHOT 146。启动时必须核对版本与账本，旧估值无权发送。

已进行核心库和 Linux 工作区编译检查。2026-12-15 UTC 首次启用条件执行版本，旧账本封存。当前不进行历史行情实验。真实双核峰值、首单到成交、私人校准改善、净利润、接管与稳定性均未验收。有限报价覆盖、时延近似、联合分布与统计局限见[估值审计](QUOTE_VALUATION_AUDIT.md)。


## d11c9b1c 双核实盘记录

Trader 启动后因决策时序故障触发模型退役，随后安全证据缺失时尝试续期，进程退出。独立 Watchdog 接管后确认空仓、无活动订单、无未决命令。此次运行没有经济报价入选。

以生产账本中 912 条带 live_scan 的决策统计，累计 13,030 个方案记录（含基准及拒绝），累计扫描 504.129 ms，按最近秩取中位数 0.504 ms、P95 0.787 ms、P99 2.203 ms、最大 4.183 ms。扫描记录的本地样本最大 58，双腿联合评分为零。另有 1,895 条 Unknown，其中 1,842 条记录合并的深度或资金费时间原因。Trader 服务内存峰值约 345 MiB。短时未达到最大样本、排位和双腿组合负载。切换模型记录约 205 MB，主要是全距离统计重复写入。

后续修复针对异步结果的时序、续期证据检查、发布距离投影和拒绝原因拆分。须独立复核修复后的实际运行。

## 当前源码变更的验收边界

共享工作树中已分开记录深度与时间原因、单腿安全与经济过滤、联合下界和未入选空仓现金分解。保护续期复验及旧有效发布保留逻辑已调整。交接审计只核验证据，不切换实例。旧运行记录中的合并原因不能据此重新分摊。没有新版持续运行数据，不能把联合评分增加、内存稳定、写入下降、估值获利或跨版本恢复列为已验收。

## 当前实现

- [估值与联合选择](QUOTE_IMPLEMENTATION.md) 在同一决策中共享衰减记忆、请求容量、单腿结果、按样本和排位划分的 Keep 效用与优势区间。成交预测不再重复终端估值。实际发送和第二腿复核仍独立。
- [审计边界](QUOTE_VALUATION_AUDIT.md) 保留有限价量提案、命令延迟近似、排位耦合和择优偏差的限制。`live_scan.local_rows` 是匹配本次时间窗和价差的路径数。盘口、深度与 Mark 变化以发布切面为准。
- 发布使用 Git SHA。同步状态持久化、截断后恢复、故障接管和连续 SOLUSDC 验收仍待验证。不能证明恢复能力时拒绝切换，禁止清空历史或重置授权。
- Trader 从本次 BeginWarmup 实时预热，私有校准排除前次启动的订单和命令。

## SOLUSDC 双侧控制器验证记录（2026-12-16）

旧版本的部署检查不适用于当前账本格式。

按 operating_window 中的 service_identity.sequence 分开。1664164 有 363 个窗口，授权 3630.472417452 秒，两侧确认 348.131193671 秒，单侧确认 1996.917035618 秒，两侧均未确认 1285.424188163 秒。145 次观察到的成交中 23 次反向已确认。54 次已完成反向恢复合计 227.871393676 秒，不能据此推断分位数。成交现金变动合计 −1.1391 USDC。只有 355 个窗口报告交易财富变动，不以其合计代替完整收益。2793403 的 7 个窗口是另外一次运行，不拼接。

1664164 的 145336 次应用决策中有 80882 次 Unknown，含 69406 次条件估值截止和 5821 次求解资源拒绝。scan_fifo_classes 总计 231511039，表示候选排位规模，不表示实际遍历次数。假设是在途 Post 已使用完整区间包络时，先扫描同一未确认代际的排位再丢弃结果会降低可估覆盖。对存在 H 内服务、没有后验的在途 Post 直接评价安装和拒绝支持，仍积分另一侧排位。拒绝表示从未安装，已记账成交或零拒绝概率不读取拒绝分支。撤单和改单保留原代际的拒绝估值。检查区间包含不同排位和联合校准下的完整比较。

本地源码从 3b37161f 及当时工作区出发。c5f2976b 已通过 99 项核心测试和本地 Linux 发布包检查。后续在途优化通过 101 项核心调试测试。Linux 测试程序的编译与执行分别报告。生产资格仍为 NotVerified。下一次真实运行比较每个授权窗口的条件超时占比、双侧各层覆盖、反向存续与恢复、实际成交后收益、资金和完整净财富、拒绝、延迟及峰值内存。按持仓与空仓分别核对。未知、负改善、证据缺失和安全拒绝保持分离。

## 2026-12-16 全系统审计与第一批修复（交接）

起点 main 0c74f44a。依据是 research/SOLUSDC 的实盘归档和源码逐行核对。东京主机 SSH 在握手前被关闭，未取到新日志，本节没有新的实盘数据。只执行了 Linux 目标的 `cargo check --workspace --all-features --all-targets`，退出码 0，警告 0。未运行测试，未部署。

归档里服务 3166761（26d4f163）188 秒内 8643 次应用决策只有 13 次产生命令，双侧确认 0 秒。成交后 100 ms 的方向调整中价变动基本抵消报价时的优势（377dd6ff：43 笔 +0.14635 对 −0.14770 USDC；404d90d4：9 笔 +0.0303 对 −0.0478 USDC）。因此「算完不挂第二侧」有一部分是估值本身的结论，不能全部当作缺陷。

### 已核实的阻塞点

| 层 | 位置 | 行为 | 状态 |
|---|---|---|---|
| 估值 | control/decide.rs `prepare` 的 robust_fifo | 撤单赔率未被私人标签识别时，已有的排位后验被丢弃，改取所有排位的最小值。补第二侧等于要求单腿为正 | 本批已改，后验一律按概率积分 |
| 估值 | control/surface.rs `service_profile` 的 bounded | 任一侧已有挂单时，补侧价位只要有一条历史路径入队未识别就整档返回 None。空仓无单时同样的缺证进入区间估值 | 未改。`opening_interval` 只覆盖两侧均无旧单，扩展到含已挂单需要重新推导包络 |
| 估值 | control/decide.rs `condition_cut` | 域内每组时钟各做一次 `window_at` 全量扫描，共用决策预算，超时没有可用的中间结果 | 未改。本批只把域为空时的原因拆成记忆基、价差、挂单延迟、期限四种 |
| 排位 | control/execution.rs `QueueEntry::rest` | 新单确认后要等一笔交易所时间晚于首个生效后深度帧的聚合成交才落定排位。SOLUSDC 成交包间隔约 2 秒，期间该侧锁定，另一侧须在全部可达排位下为正 | 未改，注释已按实际条件更正 |
| 排位 | control/decide.rs `resolve_dependency` | 命令在途且自有展示量有歧义时所有候选记 pending_deferred，一个往返内不出单 | 未改 |
| 预算 | deploy/live.json scheduling.decision_ms = 5 | 决策线程的墙钟上限，排队时间计入。归档中条件估值截止占应用决策约 13% | 未改，需要目标机实测后再定 |
| 执行 | journal.rs `publish` | 每条持久化记录都在事件线程上重写整份账户文件并 fsync 文件和目录。一张单从决策到回执至少 5 至 7 次 | 未改，属于持久化与恢复的结构改动 |
| 执行 | engine/event_reducer.rs Fill 与 Cash | 成交后 health 置空，`next_work` 在 RefreshHealth 完成前不决策也不发单。有在途命令时退回周期刷新，累计量先于逐笔到达时升级为全量对账 | 未改，属于规范「成交后连续控制合同」第 1、2 条的范围 |
| 执行 | driver/tick.rs | 刷新或恢复在途时不发任何命令，一次只允许一组命令在途 | 未改 |

没有发现写反的比较或永不清除的状态。共同模式是一处证据不全就让整笔决策或整个价位作废。

### 本批改动

- 排位后验按概率积分，只有区间排位取最差值。规范 §2 对应条文同步修改。
- `Surface::unsupported_reason` 给出历史样本不可用的实际原因。新增字符串 `Unknown: path placement lag mismatch`，经营指标归入 unknown_path。
- 删除编译器报告无调用者的 `OperatingLedger::earliest_gap`、`Book::validate_restored`、`Information::holds`、reward.rs 的未用导入和 `Recovery::new` 的未用参数。
- 更正 `queue_entering`、`QueueRest::Waiting` 和决策预算的注释。

### 第二批：删除无消费者的兼容代码

东京实际部署过的版本模型格式号均为 79，模型不随账户文件持久化，每次启动重新预热。main 上保留的 80、81 格式读取路径没有任何数据来源，已删除：ExecutionEvidence 的五个 legacy 计数、ConfirmationLatencyPoint 的箱内矩、CommandLawBasis.outcome_share_known、ConfirmationLatencyLaw 的 operations、amend_terminated、rejected、phase_breakpoints、phase_selection、formed_through_ns 及 PhaseSelection 类型和对应校验。`Model::supported_schema` 只接受当前格式 82。`Event::WithdrawUnsent.delivery_timeout_ns` 及其旧记录回放分支同时删除。DEEP_AUDIT.md 中关于 80、81 兼容的描述不再适用。

daemon.rs、engine.rs、runlog.rs 中提到 durability worker 的注释改为实际行为，即账户文件在事件线程同步发布。

已挂单场景的缺证区间估值本批没有做。`opening_interval` 的现金包络假定没有旧单，加入旧单后要同时包住旧单在持单期的成交、在释放段的续持和与 Keep 的配对，包络错误会给出不保守的下界。在只做编译检查的约束下不改这一处。

### 2026-12-17 01:47 UTC 实盘崩溃与修复

协作者 01:09 UTC 部署的 a1b1fcd8 运行 37 分 58 秒后以 SIGSEGV 退出（systemd status 139）。内核记录为主线程在地址 0 执行 `lock dec`，符号解析为释放 `imbl_sized_chunks::Chunk<Arc<control::surface::Sample>, 64>` 时逐个释放元素，其中一个元素为空指针。Watchdog 随即接管，接管后状态为持仓 0、活动订单 0、未决命令 0。

`Surface::samples` 是仓库里唯一对 `imbl::Vector` 做中间删除（`remove(index)`，库内实现为 split_off 加 append）、`retain` 和 `iter_mut` 的容器，其余 imbl 向量只有头尾进出。崩溃时 surface_storage_bytes 为 2084520，surface_skipped_capacity 为 5030，样本库已满并在持续淘汰。仓库自身的 unsafe 只有 libc 调用。据此判断空指针来自 imbl 7.0.2 的树操作，未在库内定位到具体缺陷。`samples` 已改为 `Arc<Vec<Arc<Sample>>>`，序列化仍是序列，读取路径不变。修复后尚无实盘运行，不能据此声称崩溃已消除。

同一次运行（服务 2187643，授权 2267.5 秒）的经营计数：两侧确认 6.5285%，单侧 41.4711%，无单 52.0002%。持仓授权 1599.3 秒，其中反向确认 34.2693%。68622 次应用决策中 Baseline 33874、PendingEntry 15381、Unknown 19177、Candidate 190，条件估值截止 14855 次。买卖两侧生成报价价位 62683 和 61762 个，进入估值 1388 和 2144 个。扫描时最优价行情领先深度 48979 次，对齐 18592 次。psi_io_full 237.4 秒。66 笔 Maker 成交，gross_cash +0.0983 USDC。日志中 recovery cycle expired 89 次，account refresh required: held ACCOUNT_UPDATE does not match the booked fill 5 次，account_gap_ns 279.2 秒。

### 2026-12-17 02:35 至 02:56 UTC 第二次部署与当前停机状态

9d340bd2（样本库修复加控制套接字修复）02:35:52 启动，02:40:42 停机，运行 4 分 50 秒。期间 7 笔 Maker 成交，gross_cash +0.0471 USDC，权益从 45.9247 升到 45.9718 USDC。样本库在约 4.8 分钟时达到 2082400 字节并开始淘汰，没有出现段错误。运行时间短于上次崩溃前的 38 分钟，不能据此认定样本库修复有效。

停机日志为 `scheduler driver failed: post-only quote at or through opposite touch`。决策是一组双腿报价，卖 207 手 @5530 加买 10 手 @5529。一次轻量账户刷新占用 0.48 秒，期间触价从 5529/5530 移到 5528/5529。`start_dispatch` 已写入首腿 Attempt，次腿 Attempt 被报价资格检查拒绝，该拒绝作为致命错误返回。#952 只覆盖被选中的命令仍为 Prepared 的情形，#953 补上成对发送的次腿：仍为 Prepared 且资格检查拒绝的 Maker 命令走已有的 WithdrawUnsent，其余失败仍然致命。

停机后 Watchdog 接管，持仓 0，交易所没有挂单。每轮恢复都完成（约 0.9 秒，19 个请求），结论始终是 `missing_known_order:531` 和 `unresolved_command:638`，随后进入 recovery_not_converging。638 是首腿 Post，Attempt 已落盘，请求从未写出。原实现把按订单标识查询得到的「订单不存在」一律视为无证据，这类命令没有任何收口路径。#954 增加证明规则：Binance 只在 serverTime − timestamp ≤ recvWindow 且 timestamp < serverTime + 1000 时接受签名请求，恢复周期开始时间晚于 Attempt 超过两者之和、订单无已入账成交、命令状态为 Unknown、查询应答为 −2013 时，按未送达拒绝收口。Attempted 状态不适用，因为本进程的写入者可能仍在。

部署流程在这种状态下无法前进。`mm-release-install.sh` 要求全部 mm 单元已停且不存在 emergency/core.wal，`mm-deploy.sh stop` 要求 Watchdog 证明干净停机，而运行中的 Watchdog 是 a53f37d0 发布包（9d340bd2），没有 #954 的规则。a54d6a44 的发布包 c57ba41b 已构建并上传到 /var/tmp/mm-upload.lCYn0P3hm8，清单校验通过，服务单元和 live.json 与现装版本逐字节相同，尚未安装。把 /opt/mm/current 改指新发布包并重启 Watchdog 需要维护者批准。

a1b1fcd8 那次运行里账户文件每次发布的耗时在空载 Watchdog 上为 p50 14.7 至 15.7 ms、最大 23.2 ms（core.wal 约 1.08 MB），Trader 负载下出现过 298 ms 的单次提交。

### 2026-12-17 03:57 UTC 之后：核账收口、交还与第三次运行

维护者批准后，把 a54d6a44 的发布包 c57ba41b 复制到 /opt/mm/releases，停 Watchdog，将 /opt/mm/current 改指该包并重启 Watchdog。这一步绕过了 `mm-release-install.sh` 的两项前置检查（全部 mm 单元已停、不存在 emergency/core.wal），清单校验照常执行。新 Watchdog 的首轮恢复后 active_orders、pending_commands、unknown_commands 均为 0，recovery_issues 为空。随后 `mm-deploy.sh stop` 在记录 2386156 交还，`mm-deploy.sh start` 安装并启动 bb792d3b（发布包 4e7d6872），04:00:41 UTC 起运行。

04:20:38 UTC 的快照（授权 1191.4 秒）：25 笔 Maker 成交，决策 26373 次，出命令 84 次，两侧确认 2.4234%，单侧 40.1153%，无单 57.4611%，持仓时反向确认 36.6257%，条件估值截止 2474 次。样本库 2091920 字节，surface_skipped_capacity 4573，内核日志没有段错误。account_gap_ns 260.8 秒，占授权时间 21.9%。日志里 recovery cycle expired 48 次，其中 Commit 24 次、AccountAfter 22 次。运行至 04:30:54 UTC 仍为 active。

### 04:30 UTC 对账不收敛与停机

bb792d3b 在 04:30 UTC 前后锁定 recovery_not_converging，此时持仓 197 手多头、没有挂单。04:36:30 的快照为授权 2142.6 秒、31 笔成交、account_gap_ns 879.7 秒、两侧确认 3.7427%。恢复周期在 Commit 阶段以 960 至 998 ms 超过 950 ms 上限，core.wal 为 1.25 至 1.32 MB。样本库满载运行约 30 分钟，内核日志没有段错误；运行时长仍短于 a1b1fcd8 崩溃前的 38 分钟。

04:38 UTC 执行 `mm-deploy.sh stop`。Trader 因恢复周期继续超时未能完成干净停机（`real did not complete a clean stop`），systemd 在 TimeoutStopUSec 后终止它，Watchdog 接管。04:48:39 UTC 持仓 0、活动订单 0、未决命令 0，marked_wealth 46.0383 USDC。本机停止脚本在 290 秒时被本地超时结束，服务器侧流程继续执行到上述结果。当前 Trader 为 failed，Watchdog 为 active，接管尚未交还，没有再启动。

在账户文件有界之前重启只会重复这一过程。

### 2026-12-17 05:15 UTC 之后：四项修复上线后的运行

合并并部署的改动：#957 账户文件只写仍有后续作用的命令；#959 完整核账首三波读取合为一波，周期上限只放弃仍需等待的周期，读应答的用量计数不单独落盘；#960 开仓方向 Maker 成交后保留账户下界，在其上只放行纯减仓命令；#961 入队排位在成交水位封口前给出临时后验。#958（部署脚本的 upgrade-watchdog、status 显示各单元实际运行的发布包、操作不因连接断开而中断）已合并，新的 status 已在主机上只读运行过，upgrade-watchdog 和改动后的 start、stop 尚未在主机上运行。

b61bd108（只含 #957，05:15:15 起 1206 秒）：core.wal 从 1303167 降到 503146 字节，wal_commit p50 11.5 ms，轻量刷新 0.36 至 0.38 秒，完整核账 0.89 秒，account_gap 5.9%，没有再锁定 recovery_not_converging。32 笔成交，两侧确认 9.3%，无单 63.8%，持仓时反向确认 33.8%，PendingEntry 占应用决策 30.9%，条件估值截止 10.4%。

9b75827d（另含 #959、#960、#961，05:38:43 起，1039 秒时）：17 笔成交，出命令 103 次，两侧确认 5.4%，无单 56.9%，持仓时反向确认 41.8%，PendingEntry 20.8%，条件估值截止 10.7%，account_gap 3.0%。两次运行行情不同，不能据此认定各项的单独效果。

同一次运行的成交现金为 −0.2399 USDC。逐笔成交显示主要来自一段库存：以 55.65 至 55.67 买入约 1.9 SOL，约 400 秒后以 55.52 卖出，其间多数时间没有反向单在簿。单笔成交数量多次达到约 1.9 至 2.05 SOL 的容量上限。

估值侧的剩余阻塞：同一次运行 scan_score_unavailable 为 246094，scan_nonpositive_gain 9622，scan_positive_gain 182，scan_reverse_queue_missing 27957。一分钟逐决策日志中的略过原因为 incomplete opening support 612 次、conditional execution deadline 316 次、reverse queue coverage 138 次、entry queue coverage 88 次。这些候选没有得到分数，原因是某条历史路径缺排位证据。对应的有界估值正在另一分支上实现，未合并。

### 2026-12-17 06:05 UTC 之后：停机、估值提速与有界估值

9b75827d 运行到 1576 秒时 marked_wealth 为 45.4103 USDC，本轮累计 −0.45 USDC，06:05 UTC 执行 `mm-deploy.sh stop`，干净停机。

之后合并的改动：#963 每次决策只对样本分类一次，区间缓存按价位保留并按字节预算分摊，决策线程的固定 5 ms 上限改为行情新鲜度余量的一半；#965 新挂反向单排位未知、另一侧有在场单时新腿入队排位未知两种情况给出效用区间，`incomplete opening support` 拆成具体原因；#966 去掉 `carry_cash_hull` 的 missing release depth 拒绝，续持单不超过仓位时的深度缺口给出区间，两张新挂反向单按共同排位取界。#964（账户文件改为基帧加追加增量帧）未合并：现有测试不覆盖引擎状态写入后重开，已要求补写入前自校验和重开测试。

验证方式的变化：#963 至 #966 和 #964 涉及估值区间和持久化格式，在 Mac 上运行了 `cargo test -p mm-core --lib`。#964 分支 105 项通过，合并 #965 后的 main 106 项通过，合并 #966 后的 main 111 项通过。连接层只能在 Linux 上运行，没有运行其测试。#966 的作者报告 #965 的路径级包络测试在关掉混合符号包络的变异下仍然通过，#966 新增了逐节点测试。

8c60b40e（含 #963、#965，06:56:55 起 1721 秒）：34 笔成交，出命令 281 次，条件估值截止 0 次，Unknown 占应用决策 3.5%，PendingEntry 24.9%，持仓时反向确认 42.6%，两侧确认 3.1%，account_gap 2.2%，首尾 marked_wealth 45.44 和 45.49 USDC。

695b4614（另含 #966，07:29:07 起，1252 秒时）：43 笔成交，出命令 214 次，持仓时反向确认 56.3%，两侧确认 8.0%，无单 50.2%，PendingEntry 28.2%，条件估值截止 0 次，每次决策扫描约 2.1 ms。584 秒时 scan_score_unavailable 18515，scan_nonpositive_gain 6079，scan_positive_gain 175，scan_numerical_gain 60789。

同一次运行按逐笔成交计算的空仓时点已实现现金（秒，成交数，USDC）：(178, 8, +0.2164)，(398, 15, +0.2727)，(517, 23, +0.1712)，(685, 28, +0.0716)，(774, 30, +0.1726)，(1031, 40, +0.0246)，(1096, 42, −0.1168)。单次持仓约 2 SOL，一个 tick 为 0.02 USDC，相邻空仓时点之间的变动多次达到 0.1 至 0.15 USDC。样本不足以判断期望的符号。

### 账户文件只增不减

04:25 UTC 前后 core.wal 为 1303167 字节。JSON 各部分占比：commands 62.9%（735 条，每条约 1.1 KB），settled_reports 9.1%（398 条），services 5.8%，orders 5.4%（455 张），requests 4.3%，ledger 4.3%，operating_ledger 4.1%，transport_evidence 3.7%（656 条）。源码里没有任何删除 commands、orders、settled_reports 或 transport_evidence 的路径。每条持久化记录重写整份文件，空载 Watchdog 上每次 14.7 至 15.7 ms。一轮完整对账 19 个请求，各自的 ServiceAttempt 都触发一次重写。实盘记录里一条命令从 Attempt 到可发送的 durable_wait_ns 为 24.6 ms，同一条命令的发送到应答为 1.5 ms。

已读代码核对的保留边界：

- 没有 WAL 重放，账户文件是唯一持久状态。`identity_watermarks` 持久化并拒绝旧标识，删除命令不会造成标识复用。
- 学习器的起点 `learning_origin` 不持久，每个进程从 BeginWarmup 重新设置，不读上一轮的命令。本轮内它按标识读已结命令（learner.rs `recount`，private_calibration.rs 和 queue_entry.rs 的标签成熟路径）。
- 离线 `operating-report` 经 `Engine::inspect_account → account::open` 读取，只取 created_ns 落在当前运营期内的命令。在 `account::open` 里删除会丢掉刚收盘那一期的报告行。
- `venue_order_price` 对仍在 orders 里的 reduce-only 订单读取同标识的 Reduce 命令，缺失时 `recovery::reconcile` 返回错误。
- 订单比命令更难删。全量对账每轮从持久水位减 5 分钟重读历史，订单不在时 `reconcile::snapshot` 报 external order，成交被当作外部成交，水位不再前进。有成交的订单还受 `validate_execution_ownership` 约束，settled_reports 受 `validate_settled_reports` 约束。

可行的第一步是在 `capture_operating_boundary` 的 reopen 之后删除命令，条件为：状态是 Confirmed、Rejected 或 Abandoned；目标订单已终结且报告已结清，或订单不在 orders；不是仍在 orders 里的订单的 Reduce；created_ns 早于当前运营期开始；标识不大于 `learning_origin.command`。同时重建 `pending_command_index` 并删除对应的 transport_evidence。这只清掉跨重启的累积，非干净停止的轮次没有 reopen。一轮运行内的增长要等学习器和收盘报告不再依赖全量命令后才能处理。本轮没有实现。

### 2026-12-17 08:25 UTC 停机与前瞻资格

695b4614 运行 56 分钟，118 笔成交，成交额约 5148 USDC，空仓时点已实现现金最低 −0.34 USDC，触及我给自己定的 −0.3 停机线，08:25 执行 `stop`，干净停机，持仓 0，权益约 45.2 USDC。

三轮运行 178 笔可配对成交按挂单时长、挂单位置、估值高低、有效样本量分组，成交后 1 秒相对中价的结果都在 −0.2 至 −0.5 跳之间，没有一组为正。模型设定的发单延迟 134 ms，实际中位约 100 ms，不是原因。`operating_window` 的累计值显示，全部已定价候选的估值合计为负（约 1.2 万行合计 −0.78），其中估值为正的不到 3%，下单的正是这一部分。每次估值的有效路径数中位约 7。结论是估值均值本身接近事实，亏损来自在噪声里取最大值。

本批新增 `control/surface/prospect.rs`，规则见规范第 2 节末段。实现点：`Census::window` 把按原样读取的成熟路径和它的冻结意向绑到 `Query`，`tilted_metered` 与 `opening_interval` 在空仓单侧开仓估值时把这条路径自身的配对效用写入 `Query.scored`，`decide::select` 在候选循环里先冻结意向再看资格，结果经 `ScanEvidence.prospect` 和 `prospect_outcomes` 随决策记录回到 `State::apply_decision`，由 `Surface::record_prospects` 入账。`operating_window` 新增 `prospect_*`（冻结意向的前瞻记录，按价位槽）和 `always_*`（每个起点的对照记录，按方向和价位槽）。

没有资格的价位槽不新增风险，所以新版本启动后先不下单，只累计记录。Linux 目标 `cargo check --workspace --all-features --all-targets` 退出码 0，警告 0。核心库测试 113 项通过，连接器测试未运行。

未验证：前瞻记录用的是模型自己的路径成交规则，不是真实成交。它能去掉择优偏差，去不掉排位模型的偏差，需要和取得资格后的真实成交对照。

### 2026-12-17 11:00 至 11:56 UTC 前瞻记录的头两轮读数

两个构建都只记录、不下单，全程持仓 0、成交 0、权益不变。单位是每手配对效用除以权益再乘 10⁶，−0.5 约等于每挂 1 SOL 亏 0.24 跳。

| 构建 | 时长 | 价位槽 | 冻结意向 预测 | 冻结意向 实际 | 每个起点 买 / 卖 | 排在队首 买 / 卖 |
|---|---|---|---|---|---|---|
| 4ab289de | 25 分钟 | 0（触价） | +0.41 | −1.36（91 个，30 个独立窗口） | −0.99 / −0.45 | 未记录 |
| 4ab289de | 25 分钟 | 1 | +0.19 | −1.24（62 个，24 个独立窗口） | −0.41 / −0.13 | 未记录 |
| 4ae13a4c | 31 分钟 | 0（触价） | +0.35 | −1.04（110 个，32 个独立窗口） | −0.25 / −0.75 | −0.10 / −0.89（各 59 个独立窗口） |
| 4ae13a4c | 31 分钟 | 1 | +0.22 | −0.27（41 个，19 个独立窗口） | −0.26 / −0.11 | −0.29 / −0.58 |

槽 2 至 5 在重估期限内几乎没有成交，均值接近 0，样本不足 20 个，没有结论。

读法：
1. 估值为正的时机，样本外是负的，而且比不挑时机还差。当前估值规则没有择时能力。
2. 不挑时机在触价和后一档挂单同样为负，量级与三轮真实成交的每笔 −0.2 至 −0.5 跳一致。
3. 假设排在队首，触价档两侧平均仍约 −0.5，与排在队尾没有可分辨的差别。这一条只有 31 分钟，买卖两侧差异主要是这段时间的价格漂移，结论强度低。
4. 没有任何价位槽取得资格，所以系统没有下单。

后续把资格门槛改为同尾概率的 Student 分位数，独立窗口很少时不会凭两三个样本放行（`prospect::student`）。核心库测试 114 项通过，Linux 目标编译检查退出码 0。

未做：按价差状态（1 跳与多跳）拆分价位槽；记录私人成交时的排位后验，用来核对公开路径成交规则；#964 增量账本的迁移。

### 下一步

1. 账户文件有界化。先做上面 reopen 时删除上一轮已结命令，再让学习器和收盘报告改读自己的摘要。
2. 完整对账一轮约 0.9 至 1.1 秒，上限 950 ms。先看第 1 项之后的周期时长，再决定是否并行读取。
3. 已挂单场景的缺证区间估值，需要先有能运行的性质检验。
4. 入队排位落定不依赖下一笔成交的证明方式。
5. 成交后已有责任可证明安全时缩小保护范围。
6. `mm-release-install.sh` 在未交还的接管下无法升级 Watchdog，需要一条受控的升级路径。
