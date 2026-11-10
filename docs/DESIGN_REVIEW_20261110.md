# 2026-11-10 设计与源码审查

审查对象：2026-11-10当时的模型、缓存、调度、时间和观测桥源码。本文是有日期的缺陷证据，不是现行任务清单或第二套目标；唯一规范是 [FINAL_SYSTEM_DESIGN.md](FINAL_SYSTEM_DESIGN.md)，修复与审核由 [AGENT_COORDINATION.md](AGENT_COORDINATION.md) 跟踪。生产专注做市，研究与统计验收按需离线进行。

## 结论

联合队列、执行延迟、成交后价格和库存继续价值具有合理控制语义，应保留；复杂数学不能自动创造费用后的优势。最终结构为一个精简实盘进程，离线工具构建并检验发布包；线上增量推断、有限动作价值比较、风险与执行，必要事实日志供事后复查。状态自适应与参数训练分开。不给生产增加拟合器、参考解、基线影子策略、自动实验、统计认证或报告服务。

第一优先级不是增加模型维度，而是修正确实影响事实、决策身份与调度的缺陷。当前实现尚不能宣布已具备可盈利的自主做市闭环。

## 1. 源码发现

### D1 — P0：缓存没有完整的控制状态身份

证据：[value_cache.rs](../crates/mm-core/src/joint/value_cache.rs)，`cache_key`、`quantize`、`lookup`。

- key 包含 artifact hash、精确浮点时间和取整坐标，但不包含 `State.mode`。相同时间、连续坐标而订单/FSM mode 不同，会读到相同缓存条目。
- 不同连续状态落入同一最近网格时直接返回同一个 `choice/value`；没有状态距离误差或重新评价动作优势。相近后验不保证相同最优动作。
- key 的时间精确到浮点 bits，推进时间后天然无命中；这和粗量化状态并用，既没有清晰的误差合同，也没有已证明的性能收益。
- `insert` 每次向 FIFO 索引追加 key，重复更新同 key 没有同步去重；条目数量上限不证明索引内存有界。

最小反例已运行：域 `[0,1]`、两个 mode；插入 mode=0、x=0.2，再查 mode=1、x=0.2，返回 Some；插入 x=0.1，再查 x=0.4，也返回 Some。以“应拒绝不受支持复用”为断言，两项均失败。

修复裁决：先禁用动作缓存，只用当前事实重算有限候选。之后若缓存继续价值，key 保留所有离散控制状态、版本与时间合同，近似误差需可解释。不能仅补一个 mode 字段便认为动作复用已可靠。

### D2 — P0：缓存副作用污染制品身份，命中与未命中验证不同

证据：[qvi_runtime.rs](../crates/mm-core/src/joint/qvi_runtime.rs)，`Artifact::propose`；[engine.rs](../crates/mm-core/src/engine.rs)，`decide_continuous`、`Event::ContinuousDecision`；[controller.rs](../crates/mm-core/src/joint/controller.rs)，`fingerprint`。

`fingerprint(self)` 对整个可序列化 Artifact 求哈希，包含 `ValueCache` 的条目和 hits/misses。lookup 即使未命中也增加 misses；insert 又改变缓存。因而同一模型/价值的身份随查询而变，前后生成的 hash 不稳定。当前异常命中率还可能掩盖 D1，不能把“很少命中”当作 D1 安全证明。

缓存命中分支直接返回 Proposal，跳过后面 `increases_risk` 的未知价值误差、委托风险状态、contract 和 mark 同步检查；未命中条目还写 `operator_error_money=0.0`，未提供该零误差的论据。下游仍有共享 prepare/风险/发送门，因此本审查不把它直接等同于已证明可绕过全部风控下单；问题是两条经济 Proposal 路径合同不等价。

`decide_continuous` 先在活动 artifact 上调用 propose，再用 Event 应用路径重算 expected；可变缓存会干扰第二次求值及其 hash，存在证书比对/重放不一致风险。此处是调用链推断，未构造完整账户下单复现。

第三个最小反例已运行：对空 `ValueCache` 求序列化 hash，做一次 miss 后再求 hash，两者不同，“运行计数不应改变语义身份”的断言失败。该实验直接证明缓存序列化有副作用；结合 Artifact 包含缓存的源码确定制品身份受影响。

修复裁决：不可变发布包独立 hash；加速状态放在可丢弃、非语义身份对象中。缓存命中/未命中都走同一最终检查。验证冷/热/禁用缓存、正常决策与重放结果一致，不用把两次完整求解都留在热路径来掩盖身份问题。

### D3 — P0：忙行情会饿死调度，恢复网络又阻塞单写者

证据：[daemon.rs](../crates/exchange-connectors/src/daemon.rs)，`rx.try_recv` 后只有 `Empty` 才 `driver.tick`；[driver.rs](../crates/exchange-connectors/src/driver.rs)，`tick`/`RecoveryTransport`；[auto_recovery.rs](../crates/exchange-connectors/src/auto_recovery.rs)，`Recovery::step`。

持续输入下队列可以始终非空，driver 没有运行保证；租约续期、超时处理、恢复、deadman 和执行都可能得不到服务。即使当前安全逻辑最终拒绝过期请求，这也足以破坏做市可用性和及时撤险能力。

driver 在同线程同步查询账户/历史；等待网络时反应器不能及时消费新成交/行情。不能仅看 `decide` 耗时认定系统低延迟。

修复裁决：有界事实批次后按单调期限服务保护与执行；I/O worker 只做受门控的网络工作，把结果送回单写者。不需要增加研究调度平台。验收注入持续行情、慢 REST、限流和私有成交并发，检查保护期限、队列积压和剩余敞口。

### D4 — P0：服务把真实接收时间改写为出队处理时间

证据：[daemon.rs](../crates/exchange-connectors/src/daemon.rs)，保存 `Evidence::Input(record)` 后调用 `session.public/private(..., now)`；[session.rs](../crates/exchange-connectors/src/session.rs)，把传入值作为解码的 `receive_ns`。

raw record 保留 `record.receive_ns`，但规范化事实使用晚一些的 `now`。队列积压会被吞进接收时钟，污染数据年龄、延迟分析和因果回放一致性；即使有健康 TTL 的积压拒绝，也不能纠正未超限样本的时间含义。

修复裁决：socket receive 与 reactor apply 分开记录，观察标签使用真实可得时间；发送许可按当前处理/发送时钟重检。不将尚未应用的消息冒充已决策可用。验收对同一 raw 轨迹注入不同处理延迟，确认接收时间不变、年龄和过期拒绝随积压变化。

### D5 — P0：观测桥文件不等于生产数据链已经贯通

证据：[observation_bridge.rs](../crates/exchange-connectors/src/observation_bridge.rs)，`apply_frame`；对 `ObservationBridge`/`SupportDomain` 的全 crates 引用搜索仅发现该文件及其测试，未发现长期服务调用。Session 输入没有自动填充联合模型所需的 delivered/continuous。

具体实现问题：

- snapshot 的 bid 使用 `min_by_key`，多档盘口应取最大 bid；现有单档测试不能暴露。
- delta 仅用变更价位最小/最大值覆盖 coverage，不维护完整盘口，也没更新相应 best quote；delta 的范围不是已知深度覆盖范围。
- OfficialMark 写入 reference，把风险估值与参考价混同；ticker 还覆盖派生的 BBO。
- 只对 mark 输出固定的 `public_batch/mark` 观测；trade/book 没有形成完整联合标签，多个 mark 在一个帧中会覆盖成最后一个 `emitted`。
- `SupportDomain::check` 定义了 spread 检查却没在 apply_frame 中调用，size/inventory 字段也未形成完整准入检查；默认极宽支持不是校准证据。
- 私有 fill/receipt 被当作非公开观测忽略是分类行为，但仍需另外接入执行后验；当前文件不能证明该闭环存在。

修复裁决：桥读取已原子提交的 canonical Book/账户状态，不复制第二本盘口；明确联合 label 和完整帧处理，私有事实进入同一执行/队列信念。多档、删档、新 BBO、多事件同帧、mark/reference 分离和支持域越界必须覆盖。

### D6 — P1：热路径仍携带较重对象和重复工作

证据：[compile.rs](../crates/mm-core/src/joint/compile.rs)，`Program::compile` 调用 `qvi::solve[_adaptive]`；[qvi.rs](../crates/mm-core/src/joint/qvi.rs)，`solve` 遍历声明域；[engine.rs](../crates/mm-core/src/engine.rs)，状态 clone、compile_continuous、重复 propose；[journal.rs](../crates/mm-core/src/journal.rs)，durable_sync。

存在网格求解器是可用的离线资产，不应删除研究参考；但是不应在实盘反应器运行或依赖高维制品的逐事件完整复制/哈希。当前 `Engine::apply` 克隆 State、`decide_continuous` 另取状态快照；不可变价值数据若是 Vec 会产生复制开销。WAL append 逐次 sync，端到端性能没有足够实测，不能推定这是实际最大瓶颈。

修复裁决：离线编译发布，生产只载入必要模型/稀疏继续价值；不可变结构共享和增量事务按测量优化。保留 durable-before-send；若 group commit，已发送命令的依赖必须低于 durable watermark。先测 busy-market P99/P99.9、分配、序列化、落盘和排队，再决定具体改法。

### D7 — P1：统计工具不能充当持续线上认证

证据：[evidence.rs](../crates/mm-core/src/joint/evidence.rs)，`promotion` 接收 block differences 和 SE 倍数，直接比较均值±标准误；错误文本明确写 fixed-window。

这是有用的离线诊断，但不是 e-process/置信序列，没有自动解决相关性、重尾、重复选择、延迟标签或参数切换。用户要求精简实盘后，无需把它扩展成线上治理系统。统计验收在离线工具完善，生产只检查已发布权限和真实事实有效性。

## 2. 设计判断与证据边界

1. **费率来源**：基础 2/5 bp 与公开 1 亿零 maker、2.5 亿 −0.3 bp 档位仍可在当前表找到；真正的问题是旧 Futures 费率接口失效，以及资格不再只能由 Futures 成交量决定。官方要求转向 Spot `GetTradeVolume`；不能只凭账户可连接就假定已取得真实费用。[Kraken Pro fees](https://www.kraken.com/pro/fees)、[旧接口弃用说明](https://docs.kraken.com/api-reference/fee-schedules/get-fee-schedules)。
2. **请求预算**：Derivatives 与 History 各有预算，fills/accountlog 参数影响权重，恢复也要付费。nominal 50 requests/s 不能直接成为可持续报价频率；需把安全/查询/续期算入。[官方限频](https://docs.kraken.com/exchange/guides/futures/ratelimits)。
3. **不确定性不能写成零**：数值证书只对声明模型/域有效，参数和结构误差不能被一条缓存 `0.0` 取代。与 Keep 相比有改善不等于绝对盈利；Keep 也不必然安全。
4. **取消不是普通独立删失**：策略因为行情变坏而取消，其未成交样本和剩余成交机会有关。必须区分按实际管理策略的成交分布和假设一直保留订单的反事实分布。
5. **收益分母与尾部**：全部成交额与往返单边名义额相差约两倍；账户财富不能由重叠 markout 相加。未平仓、迟到费用、失败退出和停机均计入，不只统计完成的盈利回合。
6. **统计不证明未来稳定**：confidence sequences 也需要条件和目标量；过去平均盈利不等于当前市场的正优势，不同版本/尺寸不能无条件继承证据。[原始统计论文](https://arxiv.org/abs/1810.08240)。
7. **论文可借鉴，不能代替本所实验**：所引 latency 论文研究 Bybit/Binance 主动执行，不直接识别 Kraken 被动排队或盈利；它支持“实测执行选择效应”的动机。[论文](https://doi.org/10.1080/14697688.2025.2515933)。
8. **实时适应不等于实时训练**：增量市场记忆/队列后验和库存控制足以让固定发布模型动态报价；无需让所有研究常驻。越域时收缩或停新增，修订模型后重新部署。

## 3. 本轮验证与限制

- `cargo test --locked --workspace`：在到达本地 TLS/WebSocket 测试时因监听 socket 的沙箱 `PermissionDenied / Operation not permitted` 失败；该次此前汇总 169 通过、1 失败，不等于运行了后续全部测试。
- `cargo test --locked --workspace -- --skip native_tls_websocket_routes_and_pongs`：231 通过、0 失败、1 既有忽略、1 明确过滤。本地网络测试未通过认证。
- 临时 `design_review_cache_probe`：3 个期望安全合同的断言全部失败，复现 D1 的两个状态复用问题和 D2 的序列化身份变化；这组探针不计入前述既有测试通过数。临时测试入口已移除，没有改动生产 Rust 源码。
- 保留可复现探针源码于 [cache_contract_probe.rs](reviews/20261110/cache_contract_probe.rs)，它不是常驻任务或默认 Cargo 测试；预期当前代码失败，修复后应通过。运行方法：临时复制到 `crates/mm-core/tests/design_review_cache_probe.rs`，执行 `cargo test --locked -p mm-core --test design_review_cache_probe`，运行完移除临时入口。
- `verify_architecture_decisions.py`、`verify_qvi_contract_examples.py`、`evaluate_design_scenarios.py` 均运行通过；结果只证明合成合同算术，不证明本账户收益。
- 未测实盘延迟、实际 fees、真实净收益、容量或清算尾损；未读取密钥、未下单、未修改部署。该次审查未提交生产修改；当前Git和集成状态以管理文档为准。

源码结论针对审查时工作树，未来修改需重核。公开接口已存在、服务可启动、恢复/watchdog 模块已写出，与真实账户能力/端到端故障验收完成，是不同证据等级。旧状态文档中“完全未实现恢复/watchdog”的表述不能作为当前源码事实继续引用。
