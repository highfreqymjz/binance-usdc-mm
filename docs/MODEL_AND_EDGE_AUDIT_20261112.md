# 模型与盈利结论（main f60e2d3）

## 一句话结论

现在不能赚钱，也拿不出能赚钱的证据。原因有两层。第一，代码层面：仓库编不出一个能挂单的发布包（误差预算七项恒为 None，qvi.rs:482-490 → qvi_runtime.rs:490-499 拒绝一切 Post/Amend）。第二，数据层面：在 Kraken 38 个永续合约 22.2 小时的公开数据上，所有真正平仓的被动报价规则样本外扣费后都为负。在 Kraken 最高返佣档（maker −1 bp）下，训练段选出的最好规则是 −3.62 ± 1.99 bp/笔（n=97，95% CI [−7.52, +0.28]）。按最乐观的排队假设，也只有 −1.04 ± 0.99 bp（n=617）。这些是公开数据上的估计，不是真实成交，也不能代表 Binance USDC 合约。

## 证据摘要

### 盈亏（公开数据）

- 数据：Kraken Futures 38 个 PF_ 合约，2026-11-11 05:00 至 11-12 03:15 UTC，约 22.2 小时。盘口是 5 秒一次的买一/卖一快照，成交 216,734 笔。训练段 13.33 h，测试段 8.92 h。下文 ± 都是按 5 分钟块聚类的标准误；独立反驳把块放大到 900–3600 秒，标准误没有明显变大。
- 基线（挂在买一/卖一、扣费前、单腿 60 秒按中间价计值）：−2.43 ± 0.21 bp（n=5,491）。按挂单往返（maker 0 / taker 2）：−5.23 ± 0.29 bp（n=4,841）。
- 打平所需返佣：单腿约 2.4 bp；往返约 2.8 bp/腿；即使假设排在队首，也还要约 2.2 bp。目前查到的最高档：Kraken −1 bp（30 天成交 ≥ $1B）；Binance USDT-M 做市计划 Tier 3 为 −0.5 bp（门槛是全平台 maker 成交占比 1.5%）。Binance USDC 合约当前的费率和做市档位没有查到。
- 规则搜索：共 114,150 条规则，训练段没有一条过 Bonferroni 门槛（t > 4.92）。另一套 analyze.py 评估的 1198 条规则，Holm 校正后通过 0 条。
- 两条看起来为正的结果都站不住：
  - improve E1_5 [spread≥q80 & vol60≤q40]：扣费前 +2.01 ± 0.43 bp（n=368）。但这只是成交后 5 秒按中间价计值。同一批成交真正平仓为 −4.85 到 −6 bp；一半以上收益来自 PF_XMRUSD 一个合约。
  - deep2 E1_300：Holm 通过，但它是事后从测试段挑出来的。扣掉安慰剂基线（+1.51 bp）后只剩约 +3.1 bp，约 1.7 个标准误；真正平仓扣费前为 −1.07 ± 1.47 bp。
- 测试段并非干净的首次使用：之前的 study/ 分析已经用过这 22 小时的数据。
- 时间戳问题：从本机出发，快照到手比交易所时间晚约 0.13 s（中位），所以 L=0.05 s 在物理上做不到。这对结论影响很小。

### 代码

1. 发布路径挂不了单。
   - 七项误差在 qvi.rs:482-490 被写成 None，propose 因此拒绝所有 Post/Amend。
   - 只有测试代码在编译后手填 Some(0.)：venue_double/release.rs:176-184、tests/safe_exit.rs:278-282。
   - 仓库里的示例发布包是玩具：2 个隐状态、0 个特征、没有 intervention，calibration_version="synthetic-example-only"。
2. 数据进不了模型。
   - 没有代码把 WAL 或录制的行情转成 observed_training::Sequence。
   - 拟合只覆盖速率字段。drift、variance、wealth、reset（也就是逆向选择）全靠手写。
   - 拟合输出的 Model 也转不成打包要的 Program。
3. 一成交就停机。mode_signature 精确记录全部历史订单（qvi_runtime.rs:103-132），订单又从不删除，第一笔成交之后就落入未登记的 mode。唯一走完挂单到成交的 e2e 测试被 #[ignore]（driver_e2e_tests.rs:835-836）。
4. 后验看不到量。观测标签只是"本批到了哪几类事实"的字符串（contracts.rs:484-506）。成交量、方向、深度都不进后验，设计 6.2 的队列后验在生产中不存在。
5. 延迟超标。本机 release 下每个行情事件要做两次 WAL fsync，合计约 16–18 ms，p99 更高，超过 10 ms 复核周期和设计 19.5 的 5 ms 目标。纯计算只要 0.03–0.6 ms。目标 Linux 服务器上还没测过。
6. mm-sim 的数字不能用。
   - 它不下自己的单，net_increment 恒等于 −start_wealth。
   - 基线是伪造的：Simple Maker 和 Inventory Sensitive 分别是 QVI 均值的 0.5 倍和 0.7 倍。
   - 时间单位错了，cargo run 跑不完。
   - 撤单会选中已成交的单，报 "unknown order"。
   - taker 方向抛硬币，没有逆向选择。
   - 100 条路径用同一个种子。
7. 已通过的测试（各审计实测）：observed_kernel 16、replay_acceptance 6、model_fixtures 2、model_liveness 16、model_reactor 4、safe_exit 59 通过 1 忽略、fee_schedule 8、account-economics 13、market-census unittest 36。这些测试证明会计、校验和滤波公式本身是对的，不证明能报价，也不证明能赚钱。

## 从现在到"真实账户小额验证版"的有序清单

标签说明：
- 【工程】必须修，否则系统不能安全运行，或者数字不可信。
- 【盈亏】决定赚不赚钱。
- "离线可做"指不需要真实账户、不需要连接交易所。

**建议：第 C1 项（在合规服务器上采集 Binance 数据）与 A 段并行，现在就开始。** 它最便宜，而且会决定要不要继续投入工程。如果 C1 和 C2 的结果是 Binance 上也没有边际，A、B 段的大部分投入就没有意义。

### A. 阻断发布的项（blocks_release）

**A1【工程】误差预算由离线管线计算，不再是 None 或手填 0**

- 做什么：
  - 构建期按证据计算七项误差：网格加密差给 interpolation，时间步减半给 time_discretization，截断边界敏感性给 state_truncation，时间外留出给 statistical，基线或结构对照给 structural。
  - 每一项必须附 certificate::Bound 证据，并纳入 artifact_hash。
  - 拒绝没有证据来源的 Some(0.)。测试包改用显式的测试专用开关。
- 改哪些文件：crates/mm-core/src/joint/qvi.rs:482-490、compile.rs（Program）、certificate.rs、contracts.rs:617-656（ReleaseBuild），以及 exchange-connectors/src/venue_double/release.rs:176-184、tests/safe_exit.rs:278-282。
- 离线可做：是。
- 验收：
  - 用正式路径编出的包，误差七项全部非 None，且每项都有证据哈希。
  - 删掉任一项证据，build-release 就拒绝。
  - grep 生产代码，找不到手写的 Some(0.)。

**A2【工程】录制事实 → 训练序列导出器**

- 做什么：从封口的 evidence WAL 生成 Sequence。复用 Session 的批次签名、batch_labels 和 flow 推导逻辑。每条记录同时带上接收时的特征观测（这一点顺带解决训练与推断不一致，见 B3）。输出数据集 sha256，并与 prior_evidence_hash 绑定。
- 改哪些文件：新增离线导出工具；修改 crates/mm-core/src/joint/observed_training.rs:14-30（Received 增加特征观测），复用 exchange-connectors/src/session.rs:276-298 的逻辑。
- 离线可做：是。可以先用公开行情 WAL 测试，但只能覆盖 flow=keep 的情形。
- 验收：
  - 对同一份 WAL，导出的 label 序列与线上 batch_signature 逐条一致（写一个回放对照测试）。
  - 导出 → FitObserved → ScoreObserved 能跑通。
  - 数据哈希写进发布包。

**A3【工程】拟合产物 → Program/ReleaseBuild 转换工具，并补全非速率参数的估计**

- 做什么：
  - 提供 Model 加部署参数生成 Program 的工具，包括 domain、numerical、binding、contract、expires_ns。
  - 为 drift/variance、Hawkes 的 β/A/cap/w、延迟 Hazard 分别增加 Job（latency.rs:157 的 fit 目前没有 Job 入口）。
  - 成交后 mark 位移，也就是逆向选择，见 C3。
- 改哪些文件：crates/mm-core/src/joint/job.rs、observed_training.rs:120-175、compile.rs、latency.rs、training.rs。
- 离线可做：是。只用公开数据时，只能估公开流的部分。
- 验收：
  - 从 WAL 到 build-release 全程没有手抄 JSON。
  - 每个 Job 输出样本外对数似然和校准报告。
  - calibration_version 由流程生成，不是自由字符串。

**A4【工程】去掉"一成交就停机"：参数化执行模板加 mode 目录生成器**

- 做什么：
  - 生产路径改用 parametric::Execution，只看活跃订单，价格用 SlotPrice/BBO 的相对 tick，不写死绝对 tick。
  - 写 mode 目录生成器，保证 total、filled、pending 的组合有限且完备。首版可以限制每单 1 lot，这一点需要统筹裁决。
  - 修复 session.rs:289-297：干预后回落到 initial_flow 的逻辑要改掉。
  - 统筹先裁决 prepared-unsent 与对账的冲突，再恢复被忽略的 e2e 测试。
- 改哪些文件：crates/mm-core/src/joint/qvi_runtime.rs:103-132、334-381；parametric.rs（当前 0 个测试）；exchange-connectors/src/session.rs:289-297；driver_e2e_tests.rs:835-836。
- 离线可做：是，用 venue_double 测试。
- 验收：
  - driver_e2e_tests.rs:835 那个测试取消 #[ignore] 并通过。
  - 新增 e2e 测试覆盖挂单 → ack → 部分成交 → 全成 → 撤单，以及价格移动 N 个 tick 之后再挂单，全程不出现 model_observation_unsupported 或 ModelFault。

**A5【工程】观测标签和标记要带量化内容**

- 做什么：标签或特征里要带上成交方向、相对 BBO 的价位、成交量分箱、自有价位深度和前方量。Hawkes 激发量按实际标记计算，不用编译期常数。
- 改哪些文件：crates/mm-core/src/contracts.rs:484-506；exchange-connectors/src/session.rs:281-288；belief_qvi.rs:952-985；qvi_runtime.rs:15-52（Feature 枚举）；compile.rs（attach_hawkes_memory）。
- 离线可做：是。
- 验收：
  - 给定两批事实类型相同、成交量不同的数据，后验不同（写测试断言）。
  - 自有价位前方量被消耗后，排队相关的隐状态后验相应移动。

**A6【工程】热路径延迟**

- 做什么：
  - evidence 和 decision 合并成一次持久化写，或者改成组提交。
  - artifact_hash 在 install 时算一次并缓存。
  - 删掉每次决策时整份 State 的 clone 和两遍 propose。
  - 删掉永不命中的 value_cache。
- 改哪些文件：crates/mm-core/src/engine.rs:2167-2229、3890-3906；journal.rs:160、839；qvi_runtime.rs:404-434；value_cache.rs。
- 离线可做：是。但最终数字必须在目标 Linux 服务器（NVMe）上测，Mac 上的 F_FULLFSYNC 数字不能代表线上。
- 验收：目标服务器上从接收到提案的 P99.9 ≤ 10 ms（设计 19.5 的目标是 5 ms）。hot_path_performance 三项在 release 下单线程和多线程都通过。

**A7【盈亏】同数据配对基线增量和容量工具（Q4）**

- 做什么：在同一份回放或同一实验窗口上，用同一成本和风险合同，跑 No Trade、固定价差 maker、库存敏感 maker 和候选策略，输出配对差值和块自助法置信区间，再加一条规模-冲击容量曲线。
- 改哪些文件：新增工具。只保留一套经济口径：scripts/account_economics.rs 和 crates/mm-core/src/joint/evidence.rs:204-257 二选一，另一套删除；短窗口不输出 per_day。
- 离线可做：在回放数据上可以，但回放里没有自己的排队和冲击，结果只是上界。真实增量只能来自 D 段。
- 验收：
  - 对同一数据，候选策略和基线的配对差有区间估计。
  - 1 秒窗口不再外推成"每天 69120"。
  - Q4 在这个工具存在之前不得关闭。

**A8【工程】真实发布包**

- 做什么：在 A1–A5 完成后，用真实公开数据加（D 段的）私有样本，产出带价格槽、mark、库存、风险预算特征和 Post/Cancel/Amend 模板的发布包。时间轴按 WAL 时钟编，并写清续期流程。
- 改哪些文件：examples/（示例文件注明"仅格式示例，不可加载交易"）、examples/README.md。daemon.rs:28 的发布包改为单独文件、按哈希引用：实测 1 小时、0.1 秒步长的最小模型已有 6,580,711 字节，超过默认 4 MiB 上限。
- 离线可做：是。只用公开数据时，只能产出"可加载、保守报价"的包。
- 验收：
  - verify-release 增加 --against-config 或 --wal-clock，报告有效期、时间轴、行情年龄上限（≤ 3 s）和 mode 覆盖情况，全部通过。
  - 在 venue_double 上能挂单并跑满一个会话，不进入 ModelFault。

### B. 会导致错误结果的工程项（wrong_result，排在 A 之后）

**B1【工程】批次时钟和特征默认值，否则真实数据上第一批就停机**

- 做什么：
  - 批次 law 的时钟改用交易所事件时间 E 或批次序号。目前要求相对误差 ≤ 1e-12，用的却是本机接收时刻。
  - 价格、盘口这类外生特征默认改为 Conditioned。目前默认 Predicted，容差 0。或者在 Program 校验中强制每个特征显式声明观测规则。
- 改哪些文件：crates/mm-core/src/joint/belief_qvi.rs:494-501；qvi_runtime.rs:189-195 和约 300-330 行。
- 离线可做：是。
- 验收：用录制的真实行情 WAL 回放 1 小时，不出现批次周期错误，也不出现特征预测不符导致的停机。

**B2【盈亏】决策门如实执行 lower_A = Â − ε > 0**

- 做什么：
  - 增加风险的动作必须满足"优势的下界大于 0"，否则退回 Keep。
  - 基准动作改由发布包显式声明。目前代码查找 "Keep"，所有发布包都叫 "keep"，advantage 恒为 None。
  - epsilon_a 要么改成以 USDC 为单位的真实误差界，要么输出 None 并阻止加风险。
  - next_review 按被选中的候选来取。
  - 线上候选动作集必须等于离线求解时的动作集。
  - 平局时一律选 Keep。
- 改哪些文件：crates/mm-core/src/joint/qvi.rs:877-889、942、958-1006；qvi_runtime.rs:472-499。
- 离线可做：是。
- 验收：
  - 测试一：声明 interpolation=5 USDC、优势只有 0.01 USDC 时，不挂单。
  - 测试二：advantage 在选中 Intervene 时有值。
  - 测试三：批次周期大于复核上限的包，构建期就被拒绝。

**B3【工程】训练与推断走同一条信息路径**

- 做什么：离线 score/fit 按同一个 FeatureObservation 合同调用 condition，跟线上一致。
- 改哪些文件：crates/mm-core/src/joint/observed_training.rs:68-75，对照 engine.rs:2192-2201。
- 离线可做：是。
- 验收：对同一序列，离线 score 的逐批对数似然与线上 receive 返回的逐批对数似然一致。

**B4【盈亏】费用从合同推导；支持域来自数据**

- 做什么：
  - compile 或 configure_model 时，用 contract.fee_schedule 推导或校验每条 FillLeg 的费率，不一致就拒绝；artifact 身份包含费率版本。
  - SupportDomain 改为取自训练数据的分位数，不允许 i64::MAX。
- 改哪些文件：crates/mm-core/src/joint/wealth.rs:15-25、107-119；compile.rs:137-150；contracts.rs:42-95、363-393；venue_double/release.rs:194。
- 离线可做：是。
- 验收：
  - 模型费率与合同费率不一致的包被拒。
  - 支持域超出数据覆盖范围的包被拒。

**B5【工程】Settlement 现金比较与在线失配指标**

- 做什么：
  - 现金比较改用 decimal atoms，或者带声明容差的比较。目前 execution_lift.rs:185 用 f64 精确相等。
  - 每批的对数似然写入审计账本。目前 engine.rs:2192 把它丢弃了。
- 离线可做：是。
- 验收：浮点舍入导致的误拒有回归测试覆盖；能从账本里离线画出逐批对数似然。

**B6【工程】清理两套并存的模型，标明哪些不能当证据（需要统筹裁决）**

- 做什么：
  - inference.rs、ctmc.rs、training.rs、control.rs 里的孤儿代码，以及 decision::solve、controller::solve，按设计 5.1 删除，或者标成 cfg(test)/离线工具。
  - mm-sim 在文档和 IMPLEMENTATION_STATUS 里标为"未实现，不可作为证据"。不要在它上面修出盈利数字。要修就在 mm-core 回放上重做，并按 C3 加入逆向选择。
  - 11 个 joint 文件目前 0 个单元测试，至少补上解析对照测试：Poisson 和单指数 Hawkes 的 NLL、截断几何分布的矩、两状态 CTMC 对照 expm、Hazard 似然有限差分。
- 离线可做：是。
- 验收：
  - 生产入口只剩一条。
  - mm-sim 的输出不再出现在任何验收或阶段门里。

### C. 决定赚不赚钱、但不需要真实账户的项

**C1【盈亏】在合规服务器上采集 Binance USDC 永续的逐笔 L2 增量**

- 做什么：在能合规连接 Binance 的服务器上连续采集 3–5 天以上，覆盖周末和资金费结算前后。这台 Mac 访问 Binance 返回 451，不能在这里采。
  - 先统计 RPI 成交的占比，用 nq 字段剔除。
  - 同时用 evidence-report 统计实际出现的批次签名组合，供 A5 写 batch_labels。
- 改哪些文件：tools/market-census（venues/binance_usdm.py 目前未经实网验证）。
- 离线可做：不需要账户，但需要合规的主机和网络。
- 验收：数据完整，无漏抓标记，或者漏抓已量化；有 dataset hash。

**C2【盈亏】在 C1 数据上重跑被动报价研究，加跨交易所信号**

- 做什么：
  - 用逐笔 L2 真实还原排队位置，覆盖第 2–5 档。
  - 加入跨交易所领先信号（Binance、OKX、Bybit 的中间价和成交），用于提前撤单。
  - 训练、验证、测试严格按时间分段，测试段只看一次。
  - 规则数和校正方法事先写定，并做安慰剂检验。
- 改哪些文件：tools/market-census/analyze.py，以及 scratchpad/edge2 的方法。
- 离线可做：是。
- 验收：至少一条可实现（真正平仓）的规则，样本外扣费后 95% 置信区间下界大于 0，而且不集中在单个合约或单个小时。达不到就停止投入策略，只保留基础设施。

**C3【盈亏】逆向选择估计器，以及带逆向选择的费用门**

- 做什么：
  - 按（方向、价位相对 BBO、隐状态、成交量分箱）估计成交后 Δmark 的条件分布及其不确定度，写入 reset，并做样本外 markout 校准。
  - 生产费用门（engine.rs:978-998、contracts.rs:330-356）加入逆向选择下界。目前返佣为负时，1 tick 价差会被直接放行。
- 改哪些文件：crates/mm-core/src/joint/compile.rs:174-235、belief_qvi.rs:639-675、engine.rs:978-998、contracts.rs:330-356。
- 离线可做：是，用公开成交近似。但自己挂单的毒性只能由 D2 确定。
- 验收：样本外 markout 的预测区间覆盖实测。在 Kraken 数据上，门能拦下 join 基线（扣费前 −2.43 bp）这类报价。

### D. 只能由真实账户或返佣档位决定的项（不要用模拟代替）

**D1【盈亏】确认实际 maker 费率和返佣档位**

- 要确认的数字：Binance USDC 永续当前的 maker/taker 费率，以及做市计划是否覆盖 USDC 合约、门槛是多少。目前只查到 USDT-M 的 −0.3 到 −0.5 bp，打平需要约 2.2–2.8 bp。
- 怎么确认：只能看账户实际适用的费率，或者向交易所书面确认。不能用公告或假设代替。
- 结论规则：如果能拿到的返佣远低于 C2 测出的打平返佣，在买一/卖一被动挂单这个动作域就不成立。

**D2【盈亏】小额私有采样**

- 做什么：在合规的主机和账户上（参照 AWS 东京方案，资格问题需自行确认），用最小名义下单，收集以下私有数据：
  - 下单到 ack 的延迟、私有成交推送的延迟；
  - 自己挂单的真实排队和成交率；
  - 部分成交、撤单竞态；
  - 自己成交后的 markout。
- 为什么只能实盘：这些只能由自己的订单生命周期产生，公开数据和模拟都给不出。
- 前提：A1–A6、B1–B5 已完成。在这些样本到手之前，只发布 emergency_only 或不报价的包。

**D3【盈亏】真实经济验收**

- 做什么：由对账或封口流程产出带 source_sha256 的窗口 JSON（目前没有生成程序），用 A7 的配对口径计算扣费后财富、相对基线的增量、尾损，并给出区间。
- 为什么只能实盘：只有真实成交和真实结算才算数。

## 阶段门提醒（防止误记完成）

以下各项目前不能在 16.3/16.4 或 issue 里记为完成：

- 6.2 队列后验、5.1 联合标记：生产后验只看事实类型，见 A5。
- 7.5 lower_A 门、误差证书：见 A1、B2。
- 16.4 第 4 步"时间外评分"、第 7 步/Q4"费用后财富、基线增量、尾损、容量"：没有工具，见 A2、A7。
- mm-sim 的 acceptance：三项检查都是空转，且没有被任何测试或 CI 调用。
- 挂单到成交的 e2e：唯一的测试被 #[ignore]。

不能以 mock、手工注入的 control、伪造的基线或文件存在作为完成证据（AGENTS.md）。

## 限制

- 盈亏数字只来自 Kraken 22.2 小时、5 秒快照、只有买一/卖一的公开数据。测试段 8.92 h 不是第一次使用。这些是估计，不是真实成交，不能推到 Binance。
- Kraken 加密合约的主费率表原文不在允许访问的域名内，没有读到；Binance USDC 的费率没有查到。
- 延迟数字是本机 macOS 的结果，目标服务器上没有测过。
- 本报告没有新跑代码，只综合了四份审计、一份规则研究和一份独立反驳。各条数字的出处见各审计里写明的文件:行号和测试名。
