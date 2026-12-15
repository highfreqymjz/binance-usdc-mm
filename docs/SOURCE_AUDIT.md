# SOLUSDC 源码审计

审计起点为 9f8e9c42。线上只读核对的起点为 82a5b35d。依据 #406–#411 和最终规范第九节。范围包括工作区两个 crate、服务单元、构建与交接脚本、现用文档和验证入口，按生产调用链核对。未逐行形式化证明。旧部署观测与新代码验收分开。

| 合同 | 实际路径 | 核查结果和可证伪条件 |
|---|---|---|
| P0、#408、#410 | daemon → Engine → Session::recover → Driver::check_clock → Watchdog | 旧状态 229 无法原地恢复。单独封存已核清的源期间。新 WAL 初始写入时钟锁，测量成功且完整核账才允许解除。保护未就绪时禁止增险 |
| P1、#409 | Book::snapshot / delta → DepthLevels、Flow → 价格模型 | 按快照覆盖的价格区间接增量，丢序失效。用旋转、删改和克隆检查双向排名与前缀。年龄与补充信号的预测价值仍取决于成熟样本 |
| P2、#407、#409 | LevelRemovalStatistics → QueueRemovalLaw → market_events::tail_service | 修正迟报只撤销移除却漏计净补单的问题。按左开右闭窗口计普通成交，闭窗只扫描一次待归属记录。补回尾部分布计算误差项的实际积分计数。逐档移除仅为可识别净量 |
| P3、#410 | local::finite_tail → absorption::truncated_clock / Calendar → operating_report::release | 检查零风险率、极小风险率、级数切换点和长时窗。现金区间、未解质量与真实入账时长需分开解释 |
| P4、#407 | decide::coupled_difference → advantage → delivery_bounds → Selector | 同域同行才抵消，完整及单腿发送先取包络再取库存最小值。不能保证出现严格正优势。恢复后的形成时间加入求解依赖。缺少当前形成证据的旧法则不得压住带新证据的同参发布 |
| P5、#407 | sizing::propose / Packet → SideDomain → exposure | 断点、驻点、边界、邻点形成提案。重新估值才可入选。没有全域最优保证 |
| P6、#406、#409 | commit_decision → AsyncDispatch → send_validated → private_calibration → last_consumed | 未发送、拒绝、部分执行和未知回执分开。反馈按代际，报告按原订单归集改单后成交。两种口径不能混算。发送计数包含保护动作 |
| P7、#408、#411 | resource_pressure → host::Dependencies → Lifecycle → 独立接管 | 形成时间变更可唤醒等待归因事件的求解器。一次变化无需等待下一次价格归因。预算仍不等于 RSS，跨代内存、积压及接管须实测 |
| P8、#406、#410 | operating_metrics → operating_report::outcomes / volume | 成交、费用、资金占用、机会覆盖独立核对。没有已确认 Post 时不能用服务响应数填补分母 |

触价净增加的反例为同价从 10 手变成 8 手，随后迟到普通成交 5 手。在自有量不变且无自有成交时，有符号净变化从 −2 修订为 +3，移除减 2，补单加 3。更早的已淘汰窗口不能重建。相同交易所时间不提供更细的先后证据。

本地核心库四项测试覆盖 OFI 时钟、驱动质量及斜率、深度树、截断时钟。交叉构建验证 Linux 目标。没有把这些检查当成真实成交或持续经营证据。

## 激励强度的数值工作量

MarkLaw::mean_strength 参与 integrated 及稳定性计算。旧几何尾逐手累积，成功概率 p 很小时迭代次数与 1/p 同阶。若浮点 1−p 舍入为 1，旧递推的权重甚至不会减少。宽分箱曾直接遍历最多 65,536 手，更宽时对两个相近的 digamma 值作差，尺度远大于数量时会把正激励消掉。

记尾部首手数 a、尺度 s、d=a+s、q=1−p、D=1−q exp(−y/d)。以生成函数积分得到期望激励 ∫ exp(−y) p/D [a/d+q exp(−y/d)/(dD)] dy。短尾用剩余期望上界停止，长尾用按 d p 起步的倍增区间和 16 点 Gauss 积分。积分上限由浮点精度确定，未积分余项按相对指数衰减控制。分箱采用直接短和及 Euler–Maclaurin 展开。数值对照覆盖宽区间、大尺度及几何分布的指数极限，未把有限测试解释为所有参数上的严格误差证书。无证据证明该路径是旧机占核的唯一原因。
