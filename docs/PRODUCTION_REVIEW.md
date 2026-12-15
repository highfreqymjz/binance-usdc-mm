# SOLUSDC 静态上线审查 · 2026-12-15

**NO-GO。** 仅覆盖下列静态证据。没有编译、运行测试、部署、连接账户或操作资金。FAIL 表示定位到可构造的缺陷，修复已写入工作区，验收仍为 UNKNOWN。不能据此判定线上发生过这些事件。

## 基线与范围

开始时本地 main 为 `fde59d2cc583b0f2a4b3ca9fab324ac292e121b7`，开始时比本地 origin/main 跟踪引用多 17 个提交。附件所引版本不同。Cargo.lock SHA-256 为 `164146ad26901594edb4ae52005412bba36321cf28e77c0412f57f611bb7f66c`。部署脚本指定 Rust 1.99.1，锁定离线 release、默认特性，目标依主机选择 x86_64 或 aarch64 Linux GNU。实际工具链、机器、安装清单、二进制哈希、授权、费率和账本水位均 UNKNOWN。

开始时 daemon、main、model_lifecycle、host、部署 README、部署/配置/安装脚本和两份运维文档已有未提交修改。期间还有拟合、在线更新、市场特征、学习器和引擎的并行修改。审查期间另一个写入者提交了 `21516ea2aa764e2b4492cecbc0d6ebaa2106b592`，包含本轮修复和并行修改。两提交间 git diff --binary 的 SHA-256 为 `db0847168fa33df1a01a974c53df528442bf457f44fdc1d9897e2d5c5b7f921e`。行号与函数名一起使用。没有把所有工作区差异归为本轮成果。

## 调用与数据消费者

下表路径相对于 crates 下的 exchange-connectors/src（E）与 mm-core/src（C）。连接关系来自源码，实际更新频率、计数、通过率与拒绝分布均 UNKNOWN。

|输入|生产与调用|消费者及作用|
|---|---|---|
|实例、授权、恢复|mm-real@ → mm-service → E/main.rs → daemon::run_claimed|C/engine.rs inspect_state、resume_with_handback，绑定配置、持久身份和发送者|
|公共深度、成交|E/stream.rs → protocol/market.rs → market::canonical_frame|C/engine.rs 更新市场及外部盘口，control/decide.rs 形成候选切面|
|强度、数量、激励|C/joint/hawkes.rs、control/condition.rs → joint/response.rs:942|三个区间的条件事件量进入特征，数量均值与激励分开。E/model_lifecycle/public_learner/official_mark.rs:2049 消费冻结响应|
|排位和价格路径|C/control/decide.rs:306 prepare → surface.rs:865|按 FIFO 后验及命令分支联合估值，decide.rs:630、903 积分和选择|
|库存、费率、资金费|C/ledger.rs:348、control/reward.rs、decide.rs:399–405|surface.rs:790 计价。跨结算和费率有效期不足的路径拒绝估值|
|实际命令|E/driver.rs:1220 → execution.rs:1059、1118、1155|C/engine.rs:11145、11181 持久尝试与发送复验。超时、撤改单并发仍需真实证据|
|回报及校准|E/private.rs:414 → session.rs:1316 → C/ledger.rs:348|按交易身份处理成交及费用。E/model_lifecycle/host.rs:2093 接入观察线程，反馈是否改变下一次报价 UNKNOWN|
|独立保护|mm-watchdog@ → E/watchdog.rs:386 → 应急 WAL → mm-deploy.sh handback|恢复写入权和核账。中断、重启、接管后交还未验收|

## 定位与修复

|编号和状态|位置与触发反例|影响、处置及验收条件|
|---|---|---|
|A02-1 P0 FAIL|E/protocol/market.rs:226、453。外层其他合约或错误频率、内层目标合约，或重复 stream/data|拒绝歧义包，无法排除丢深度时使订单簿失效。验收要求重桥接前不得用旧深度新增风险|
|A06-1 P0 FAIL|E/reconcile.rs:108。创建时刻 10、收到终态 11、持久尝试 12|旧事件可能被归给新命令。按尝试时刻筛选，验收要求保留订单事实且不确认该命令|
|A06-2 P0 FAIL|E/session.rs:1343。NEW 携带 FILLED|拒绝矛盾状态解除挂单责任，触发账户复核。独立成交按身份处理。验收要求重复、迟到及乱序回报均不重复入账|
|A03-1 P1 FAIL|C/control/surface.rs:757、1088 和 decide.rs:700、768。两条等权收益 1 和 1+2⁻³⁰|原二阶矩相减可能归零。改用加权中心矩，参考方差 2⁻⁶²。验收要求路径和 FIFO 两层均保留波动|
|A03-2 P1 FAIL|C/joint/response.rs:684、1143。复制已建缓存后修改视界或影响量|拒绝复用不同生成矩阵或响应输入。删除全部调用都传零时长的重复衰减及锚点 beta 拷贝。验收要求相同切面投影一致，变更输入不能命中旧算子|
|A05-1 P1 FAIL|C/control/decide.rs:449–505。所有排位并入尾部或一侧为空|原容量申请漏计尾部和空侧。按向量增长申请内存，验收要求拒绝分配时返回 Unknown，实际峰值仍需测量|
|A08-1 P0 FAIL|deploy/bin/mm-deploy.sh:300。停机报告与账本末端不一致|清学习文件前要求 WAL 结清验证，失败进入保护流程。验收要求损坏账本不清理学习文件、不宣称已平仓|
|A09-1 P0 FAIL|deploy/bin/mm-release-install.sh:50、112，E/main.rs:556、daemon.rs:828。候选程序无法读旧账本|切换单元及 current 前以 mm 身份只读检查实例，启动后再次检查。验收要求不匹配时原入口不变、无追加、无重置。无身份且未结清的中断启动也将拒绝普通恢复|
|A01-1 P2 FAIL|E/operating_metrics.rs:165、AGENTS.md、部署和运维文档|移除 r4 指标前缀及错误规范章节。只输出 ask_gap_class_* 和 bid_gap_class_*，外部消费者需同步。验收要求每侧各类总时长等于空档时长|

## 数学边界与剩余阻塞

- Hawkes 以秒为时间单位。恒定基准 μ、零激励时，区间 h 的期望包数为 μh，标记数乘平均包大小。单通道单位标记、单位包、核强度 a、衰减 β，初始强度 λ₀，0≤a<1 时，期望计数为 μh/(1−a) + (λ₀−μ/(1−a))(1−exp(−β(1−a)h))/(β(1−a))。C/joint/hawkes.rs:526、571 与 response.rs:882、942 是稳定性及传播核对点。全套数值误差、在线拟合与同毫秒分包一致性 UNKNOWN。
- FIFO 在无撤单、无穿价的单价位按 min(n,max(D−A,0)) 手计，单位为手。D=7、A=5、n=3 时成交 2。surface.rs:93、107、865 的合并依赖每一前缀的可消耗前排量不超过上界，穿价量独立于初始排位。未证明全部改单与隐藏流动性条件。
- 现金按净库存 q=q₀+买入−卖出计。空仓在 100 买 2、101 卖 1、末价 100，忽略费用时剩 1 单位，退出前收益 1，退出成本只计剩余 1。surface.rs:790、1070、1123 把起始退出基准加回一次。逐路径比较 U(C)−U(Keep)，正值用 ln(1+C/W)，负值用 C/W−(C/W)²/2。对称 ±W/2 等概率且 Keep 为零时平均效用约 −0.1098，平均现金为零。经验误差扣减没有严格覆盖保证。
- A04/A10 的事件、有效状态、成熟匹配、候选、正现金、正效用、扣减后准入、Desired、Attempt、Effect、Fill、退出、核账、成熟反馈各阶段均缺同版真实计数。不能用零填补。A05 缺目标机各分位延迟、CPU、峰值内存和积压。A07 缺真实余额、费率、杠杆、账户模式和可达库存核对。
- A08/A09 仍需证明主账本中嵌入的模型结构发生变化时如何保留永久责任。拒绝无法读取的账本只能防止错误切换。多文件 systemd 替换中断、磁盘故障、进程被杀、接管与交还均未实证。其他历史源码注释和外部 Issue 未完成逐条清理。

源码整体正确性、数学近似、数据真实性、执行安全、资金安全、恢复、部署、目标机性能、受控交易资格、持续盈利证据均为 UNKNOWN。先核实 P0 账本与保护路径，再核实行情、回报竞态与资金责任，最后核实性能及真实经济反馈。
