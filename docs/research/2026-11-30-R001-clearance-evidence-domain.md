# R-001 — 清算证据域的可达性与统计资格

日期：2026-11-30。冻结研究基线：4aa6d7c7c507a0625ca859d443e54a4ca0febf83 (#395)。
状态：源码反例已证实；修复方向批准为研究建议；实际经营资格及经济收益 NotVerified。
本记录是非规范性研究记录；FINAL_SYSTEM_DESIGN.md 仍是唯一生产合同。关联 #110、#111、#96。未修改 Rust、授权、生产配置或历史证据。

## 恢复研究状态及选择
AGENTS.md、FINAL_SYSTEM_DESIGN §§5,8,9,11,14.5,15、IMPLEMENTATION_STATUS、MATHEMATICAL_ACCEPTANCE、CLEANUP_AND_MIGRATION 已复核。保留已批准的 QR-Hawkes、共享条件成交矩、参考库存格/LocalReview、自融资账本、单写者与独立保护。#101 的旧公开反事实研究未得到正净 Edge，不将其解释为当前 SOLUSDC 实盘结论。#96/110/111 的真实前瞻、经济续值及私有识别验收仍开放。
历史实机证据 docs/evidence/2026-11-29-tokyo-public-shadow-recovery.md（旧 BTCUSDC 公开 Shadow：60s 0 完整经济决策、4698 Unknown，非当前 SOLUSDC）。现有 Live 证据来自提交说明：#369 (355e8f31) 5 USDC minNotional、0.01 SOL/lot、约 72 USDC/ SOL；#372 修复识别尾概率；#376 (98ca7b07) 首次 0.07 SOL Maker 成交及退出；#392 (7b5de905) 持 0.07 SOL 时约 78 个未成交探针占用 4.6/5 USDC 实验预留，修复零成交释放；#395 仍报告 I/O 延迟。没有直接服务器访问、真实清算样本导出、实时 PnL 或最新部署证明。选择统计资格可达性，而非再次研究已修的识别首达公式；即使执行恢复，资格阻塞仍会阻止经济经营。

## 假设
H0：在合法最小量识别、资金与合约固定且统计质量充分时，现有清算资格可以仅由该识别动作域的数据建立；对未观测数量不无依据外推。
H1：现行连续前缀将真实合法新订单规模与部分成交后的残余规模混为同一种起始清算证据要求，存在可达性反例；修复应区分直接证据与有依据的包络，而非放宽统计或风险合同。

## 源码与形式反例
- contracts.rs:212–232 最小新单量；control/select.rs:615–630 Identification 只发该价格的最小合法量。k_min(p)=max(ceil(q_min/lot),ceil(N_min/(p*lot)))（相同实际单位）。
- engine.rs:1879–1897 executable_order_quantity = 双侧总可执行义务量，即可达库存区间宽度，不是净持仓或已成交手数。order_value.rs:83–126 在 passive Attempt 且没有 open path 时捕获这一总量；后续 Post/Reduce、扩大 Amend 或模型/观测中断可能删失；186–224 订单/命令/终态/费用结清才完结路径。
- order_value.rs:228–320 先要求命令资格，筛选市场参数哈希、授权、规则和时间，再按初始 gross size 分组。从 covered=0 开始，size != covered+1 或任意删失/缺标签/同尺寸 open path 即 break；各组一半训练、一半评分，k=ceil(.95*(n_score+1))，训练至少 max(2,mandate minimum)，k<=n_score。
- 因此若合法新单 min 为7、只有从无义务状态发出的干净最小量 Post 路径，所有路径初始 gross=7，第一组不等于1，任意样本数量仍 covered=0。即使已有充分命令资格及所有其他条件成立，返回 no scored joint clearance size。若部分成交导致余量1..6，它们是该原始路径的后继，不自动成为初始 gross=1..6 的独立样本。某些重启/Cancel/Amend 路径可从残余开局，故不声称所有真实路径绝对无法产生小尺寸；也不声称已经测得此错误是现场首要拒绝原因。以 72 USDC 计算最小7 lots（5.04 USDC），1 lot 需 SOL 价格至少500 USDC 才满足5 USDC 名义量。
- order_value.rs:375,415,424,435,441,498,529,589 用 covered 同时限制几何、费用、收益、路径支持及 published maximum_order_portfolio_lots；kernel.rs:494–500,830–835 与 snapshot.rs:817–831 只以 <= 最大量检查 gross/command path，另有报价几何等检查。故简单改起点为7或把最大观察量当 covered 会隐式授权未证明的中间/残余数量。必须全链路保持集合或经证明的向下封闭包络语义。
- engine.rs:2134–2147 非零资金格必须具备 order path evidence（以及独立 Mark、退出、Funding）；因此缺项会阻止 LocalReview，正常经营不能仅靠增加合法7-lot样本保证解锁。
- order_value.rs:603–624 另有 command geometry 净现金前瞻门：训练最少39且至少授权最小样本，前瞻经验 misses <=5%；最低总数 max(78,2*m)，不是所有经营资格的样本保证；几何/支持/时间/删失仍适用。不要把下面37条的数量秩门槛误作整个资格。

## 最小数值实验（独立 Python，非生产 Rust、非回测、非市场模拟）
复刻原循环并对照精确样本集合（每组所有其他条件假定满足）：
```python
def rank(n): return (95*(n+1)+99)//100
def enough(N,m=2):
    t=N//2; s=N-t
    return t>=max(m,2) and rank(s)<=s
def prefix(groups,m=2):
    covered=0
    for size,(N,censored,opened) in sorted(groups.items()):
        if size!=covered+1 or censored or opened or not enough(N,m): break
        covered=size
    return covered
def exact(groups,m=2):
    return [s for s,(N,c,o) in sorted(groups.items()) if not c and not o and enough(N,m)]
```
实际执行结果：
|输入（N=每组数量）|原前缀|合格精确集合（仅该秩门）|
|---|---:|---|
|7:1000|0|{7}|
|1,3,7:各40|1|{1,3,7}|
|1..7:各40|7|{1..7}|
|1:100含删失，7:100完整|0|{7}|

秩门要求 n_score>=19（18时rank=19不可用）。总数最低 max(37,2*max(2,m))，m=2/10/20/50 时 37/37/40/100。七组最低 259/259/280/700 条，非真实成本估计。对每条独立删失概率 c 的说明性模型，原全无删失资格概率 (1-c)^N；c=.01，N=37/100/500/1000 时 .689449/.366032/.006570/.00004317；c=.05，N=100 时 .00592053。实际删失非独立未知，不把这些数字当市场估计。

## 统计推导和候选
现行秩公式是合适的一侧 split-conformal 秩：固定训练拟合后，若校准和未来残差可交换，未来未超过第 k 个残差的概率至少 k/(n+1)。枚举 n=19,39,99 的所有未来秩实际得到 19/20,38/40,95/100。时间切分本身不保证交换性；高频路径成簇且有政策选择，真实覆盖 NotVerified。三个各95%边际界联合保守仅85%（不假设独立），不能当95%联合或路径确定界。联合95%若确有合同要求，可预先固定尺度，用 max of normalized residuals 作单一秩分数；或 Bonferroni 逐项 alpha/3，此时校准最少59。不要擅自替换现有授权置信要求。

删失：若真实分数 S_i 未知而能证明 S_i<=U_i，则次序统计量单调，Q_k(U)>=Q_k(S)，在原交换性/固定目标等条件下仍保守。无有效上界置 +infinity（不丢弃样本）；当 n-k 个以内为无穷且其余有限时秩上界仍有限。n=19/39/99/199 对应可容许0/1/4/9个无穷。枚举把一个校准分数置无穷，覆盖计数从19/20、38/40、95/100变为20/20、39/40、96/100（首例界无穷）。不能把右删失时刻当清算完成时刻，也不能假设非信息性删失。只在实际可证明的有限支持或单侧保守包络下处理；若无限或风险不能覆盖，仍 Unknown。其他命令现金、净收益和退出证据合同保持不变。

反例：P(首次清算1秒)=.95，P(残余1 lot需100秒)=.05，且慢路径恰是观察到残余1 lot的全部路径。初始7-lot清算的95%边际分位为1秒，残余1-lot条件分位为100秒。因此不能将7-lot初始分位直接下传为所有余量条件分位；更不能仅凭“小订单应更容易成交”假设向下闭包。须用独立物理/风险上界（含失败与未决义务）或对应残余条件数据。

候选 A 保留连续前缀：改动零，但对合法单尺寸采样反例失败。B 改成从min lot开始或直接最大尺寸：成本低但下游 <= 会把未覆盖数量误当已证明，否决。C 精确证据集合+经独立验证的保守向下包络：保持现有核和库存格；直接证据可按真实合法路径形成，未覆盖分支仍 Unknown；优先。D 全局参数化/跨数量池化、加权 conformal：可能节省样本，但条件迁移和删失依赖未验证，不批准进入生产。C 复用既有 BTreeMap/区间，离线/后台分组 O(N log N) 最坏（现有同量级），查询可按排序集合 O(log K)，不引入 Trader 重型求解。

## 文献
- Lei et al. (2018), Distribution-Free Predictive Inference for Regression, https://arxiv.org/abs/1604.04173 — split conformal 基本有限样本秩。
- Oliveira et al. (2024), Split Conformal Prediction and Non-Exchangeable Data, https://jmlr.org/papers/v25/23-1553.html — 依赖数据下需额外条件及覆盖误差。
- Barber et al. (2021), The limits of distribution-free conditional predictive inference, https://arxiv.org/abs/1903.04684 — 无额外假设不能任意取得非平凡条件覆盖。
- Candès, Lei, Ren (2023), Conformalized Survival Analysis, https://www.gsb.stanford.edu/faculty-research/publications/conformalized-survival-analysis — 删失预测须满足明确假设；其下预测界方法不是直接的本项目上界替代。
- Albers et al. (2025), The Market Maker's Dilemma, https://arxiv.org/abs/2502.18625 — 已在设计引用的真实 Binance 实验表明成交概率与成交后收益需联合评价，不支持把放宽资格等同于盈利。

## 研究决策 / 实现合同（不改架构）
批准 C 的限定修正：区分原始清算统计尺寸域、合法新订单域、部分成交后的可达库存/余量域。保留单一共享执行律、真实账本、Hawkes、库存半群、现有前瞻统计及硬风险。不批准参数化外推、无证降级或增大识别授权。
1. order_value::evidence 按尺寸独立形成有效直接证据，保留样本数、窗口、删失、几何、模型和授权依赖；未证实尺寸不能使无关合法组失效。删失仍须在各自统计合同内处理；不要将上述保守秩处理用于尚未修订的其他资格门。
2. 将 maximum_order_portfolio_lots/maximum_concurrent_lots 明确定义为容量上限而非独立统计证明；仅当已证明下闭包时可继续使用单个连续证据上限，否则采用显式集合/按实际分支证据。审查 order_value、snapshot、kernel、engine 及序列化/验证/恢复消费者。独立保留几何、价格、队列、库存、现金、Funding、退出和时间条件。缺失任何可达后继风险边界则相关动作 Unknown。无需改动总体架构。
3. 验收：最小量7且样本充分时直接7-lot秩证据非零（不要求 1..6 新订单）；1,3,7 缺口不被伪造覆盖；部分成交余量 1..6 不被误当直接样本；反例慢残余必须拒绝无证转移；双边并发 gross 与单边样本不能互换；完整风险/几何/费用和实际后继证据齐备的最小可达域才允许参考策略消费；资金、亏损、发单权限不变。运行实际最小确定性核对，不引入大型测试/模拟器。
4. 独立读取当前东京 Trader/Learner 的实际只读证据，输出按同一市场身份/授权/规则窗口分组的 gross lots、path起始动作、已完成/删失/未决数量及原因、train/cal n、秩、拒绝原因、逐命令几何样本、可达残余条件证据及 terminal/funding/mark 状态。冻结 release/WAL cut；只需聚合表及少量匿名反例链，不导出凭据或全部历史。若现场首拒绝仍是其他组件，记录而不误判。
5. 真实经济结论仍须独立前瞻净财富（费用、Funding、退出成本）、成交后收益联合矩及对应统计覆盖；不能用资格通过替代盈利证据。

已证明：连续前缀反例、秩最低样本、删失全否决在假设模型下的概率、保守上界次序单调、残余条件分位反例。
已证伪：只凭合法7-lot样本数量增长即可保证当前前缀门通过；用观测最大尺寸即可认证全下闭域。
尚未解决：现场当前首拒绝及样本分布；C 的全链路生产实现/恢复、残余条件包络、联合/时间依赖覆盖、其他经济资格及真实 Edge。后续研究从第4项数据开始，不重复本轮证明。
