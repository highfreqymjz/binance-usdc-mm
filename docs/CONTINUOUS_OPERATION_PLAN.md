# 持续经营与极简运维：实施计划（维护者 2026-12-13 决定）

本页是实施中的工作计划，完成后并入 FINAL_SYSTEM_DESIGN / OPERATIONS 并删除。

## 维护者决定（原话要点）

- 系统全天候持续经营，直到主动停止、保护触发或不可恢复故障。没有用户填写的经营截止或处置截止。
- 四个时间彻底分离：t（决策切面）、H（价值表适用截止）、T（本次估值普通经济预测终点）、T_g（本次估值终端处置传播终点）。H、T、T_g 全部属于每次 Value Release 内部；任何一个到期都不触发真实撤单或平仓，Trader 只需在价值表失效前完成下一次发布。
- T_t = min(T_model, T_economic_coverage)。解除 `model.expires_ns`、`valuation_end` 与外部经营授权日期的绑定。
- T_g = T + Δ_g，Δ_g 由当前处置生成元决定：r_g(s)=e^{sL_U}1 为未结清概率，E_g(s) ≤ r_g(s)·ΔV_g(s) 进入 B 的误差；不设固定处置时长或结清概率阈值；未结责任不得视为零（无法给出区间才 Unknown）。所有比较动作共用同一终端与续值。复用 DisposalPolicy、稀疏生成元、累计矩、边界证书，不新建求解器。
- 经营报告改为真实账本任意起止切面：PnL[a,b] = W_b − W_a − F_external[a,b]；本次运行、今日、累计、未实现、费用、Funding、停机报告。报告不改变策略、不为报告平仓。
- 状态机：RUNNING → WAITING（模型暂不可用，暂停增险，自动恢复）→ STOPPING（撤单、reduce-only 清仓、核账）→ STOPPED。停止流程在已有处置权限内清仓到 0（维护者选择）；结不清由 Watchdog 继续保护并报告未结责任。
- 运维：单一固定实例名、单 Trader、独立 Watchdog。用户只提供 API 凭据 env 与品种。删除 policy、authorization.json、人工 SHA、截止日期、部署报告、多阶段审批。五个操作：start、stop、restart、update、status。update = 安全停止 → 安装新版 → 重启（冷升级）。同版重启恢复原状态；不兼容的模型和可重建缓存丢弃重新学习；WAL、账务和未结责任始终保留。保留：管理员启动权限、合规与账户检查、发布完整性、唯一发送者、WAL、Watchdog、自动核账。
- 完成后重新构建完整正式发布包，脚本与二进制同版。

## 已发现的缺陷（需一并修复）

- #894 生成的 mandate 缺 Rust 必需字段 `provenance`、`quote_sides`、`exit_policy`。
- 启动器（mm-real-run / mm-watchdog-run）仍要求 authorization.json。
- 新实例开账基准（account_inception_ms）。

## 步骤

1. Rust 时间分离
   - risk.rs：RiskMandate 删除 `expires_ns`、`disposal_cutoff_ns`、`operating_start_not_before_ns`；`complete()` 只要求 operating、quote_sides、exit_policy。
   - model.rs：`expires_ns` → 模型自身经济有效域（构建时刻 + 证据窗口），`economic_valid_until` 不再来自 mandate。
   - learner/host/model_lifecycle：模型有效期按证据计算；安装检查不再比较 mandate T。
   - engine.rs：`valuation_end` = 模型经济终点；`session_expired`/`risk_send_deadline_ns` 改为运行权限 + 发送适用域；`funding_horizon_from_facts` 使用本次发布内部 T 与 T_g 上界。
   - publication.rs：处置传播长度按 r_g 与 ΔV_g 自适应确定 T_g；snapshot 持有本次 H、T、T_g。
   - capture_operating_boundary 与 learner 经营期结账：改为真实账本起止切面。
   - session/driver/daemon/operating_metrics：去掉对 mandate T/T_g 的依赖。
2. 运维
   - `versions` 子命令（已加）。
   - mm-mkconfig.py：只需 venue/symbol，mandate = {operating:{}, provenance, quote_sides 双边, exit_policy "reduce"}；账户设置读取核对；开账基准 = 生成时刻。
   - 启动器：删除 authorization.json；保留发布清单完整性校验、配置 SHA 由启动器自算并传给 Rust、合规停机、唯一发送者、Watchdog 接管期间拒绝启动。
   - mm-deploy.sh：start、stop、restart、update、status；update 冷升级；按 `versions` 判断是否丢弃模型与可重建缓存。
   - 停止流程：撤单 + reduce-only 清仓 + 核账；结不清时 Watchdog 保持保护。
3. 清理文档、Issue 与过时测试合同；编译；重新构建完整正式发布包。
