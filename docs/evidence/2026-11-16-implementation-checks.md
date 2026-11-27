# #107 本轮实现与检查记录

> 历史归档。下文保留当时的版本、命令与实测结果。当前目标见[最终设计](../FINAL_SYSTEM_DESIGN.md)，实现进度以[实现状态](../IMPLEMENTATION_STATUS.md)为准。

> 证据索引（2026-11-20）。该版本的实现与检查范围，供重建源代码和历史行为使用。 下文的日期、SHA 和运行结果按原记录解释。[当前实施状态](../IMPLEMENTATION_STATUS.md)

本地日期 2026-11-16（America/New_York）。本记录对应最终设计 §3–7、§9、§12、§15–19；这是实际代码与人工定向核验的交付记录，不是 §16 完成证书。

## 身份与集成

- 最新远端 main：`48ecd7c18c08f36c44bba4d53acc6c7ac7aa7aad`，本轮 `git fetch origin main` 已核对，没有 main 独有而当前分支遗漏的提交。
- 本轮起点：`5ca348292f7e6221bcb4f99f0a3462f71316572f`，已在本地串行整合 #145 的共同因子、隐藏生效、成交配对和风险修改；GitHub PR #145 仍 OPEN/CONFLICTING，不能记为已经合并到远端 main。
- 实现文件清单：`2026-11-16-changed-files.txt`（当时的记录名，当前可用 `git show --name-only 53f24463dedef6b3818e8eb177c54a4949211080` 核对提交路径）。示例/fixture迁移独立提交 `22e98c4`，实现提交：`53f24463dedef6b3818e8eb177c54a4949211080`。随后的文档提交只补证据身份。
- State schema 20；Release schema 7；联合 continuation v5；训练数据 `mm-training-dataset-v2`。旧字段/schema 不走兼容默认。
- 目标服务器仍运行另一旧提交；见 [目标机审计](2026-11-16-target-audit.md)。此代码没有部署到目标机，也没有启用 Real。

## 实际改动与所有权

总控独占整合 engine/contracts/input/session/reconcile/learning 及最终文档。模型 owner 独占 belief_qvi/parametric/release_builder/release_calibration/training_export；QVI owner 独占 qvi/qvi_runtime/compile；账户/安全 owner 完成其原有保护与发布文件后交还，并独占 status 和目标机审计。并行文件交接后才由总控做格式与最终集成。

- Canonical 真实 Fill 与终态同一 WAL 事务；减险最后 Fill/终态按一次通知条件化；部分/全量/零成交及价格改善的物理财富只记一次。重复私有通知和晚到费用不增加样本，缺逐笔成交保持 UNKNOWN。
- 撤销旧订单并拒绝 GTX 改单时，以稳定 client id 与 intent.previous_price 关联，交易所 order id 不被误当成本地 id。
- 联合 K 连接独立 Mark/BBO、已知报价锚点、隐藏订单/通知、参数记忆、部分成交、实际单位和财富；同模型 posterior 热更新不复制/重发整个 Artifact。
- 固定原点先求整数纳秒差，避免当前 epoch 下约百纳秒的真实观察被浮点投影合并。数值域 offset ≤ 2^52 ns，严格反解仅用于整数观察；数值复核截止用精确向上取整；T 直接用绝对整数 expires_ns。重过滤保留安装谱系的原点。旧绝对浮点函数及训练精度兼容入口已删除。
- 同 K 有限常系数子域提取真实生成元，检查闭包/吸收，接入局部金额算子界和 CTMC Poisson 尾残差；未证明的一般域仍保留 Unknown。
- 真实敞口时间按收包/应用分段；迟到变化保守补计，迟到平仓不退还消费。实际 Funding 截止使用真实 /time 来源、接收锚点、不确定性上界及整数 T。
- 当前状态显示重新检查事实 TTL、保护、授权和证书身份；历史 Ready 不能作为当前许可，无模型明确显示 model_missing。
- 发布/启动器绑定配置、账户/市场、批准 g、二进制与 manifest；保留独立 watchdog、fencing、durable-before-send、UNKNOWN、核账以及恢复责任。
- 删除旧示例入口与旧 checkpoint fixture；保留固定输入协议/安全 fixture。workspace 仍恰好两个 crate。Dense 数学诊断原语仍存在，生产 ModelRelease 要求 Joint；不宣称所有遗留计算源码已全部删除。

## 最终定向检查

本机：Darwin arm64，`rustc 1.99.1 (58cf8f9c3 2026-10-13)`，`cargo 1.99.1 (5f94df478 2026-08-27)`。没有运行 CI、策略回测、交易所仿真或真实下单。

Core 命令统一为：

```sh
cargo test -p mm-core --lib FILTER --locked --offline -- --nocapture
```

| FILTER | 结果 | 范围 |
|---|---:|---|
| joint_notification_invariants | 23/23 PASS | 同 K 物理财富/通知/去重/IOC/BBO、epoch 与精确整数 duration |
| runtime_invariants | 17/17 PASS | 固定 g、有限尾值、重算数值界、原点/截止和严格 schema |
| status::safety_invariants | 4/4 PASS | TTL、模型缺失、当前许可与历史 readiness 分离 |
| engine::learning_tests | 14/14 PASS | Canonical/WAL/学习持久水位、一次记账、真实生产者评分、原子替换 |
| engine::wealth_tests | 21/21 PASS | 资金/敞口/Funding/到期及整数时间；旧浮点兼容测试已删除 |
| sparse_bellman_invariants | 8/8 PASS | 有向舍入、误差传播及溢出；源码自该结果后未再改变 |

Connector 命令统一为：

```sh
cargo test -p exchange-connectors --lib FILTER --features offline-tools --locked --offline -- --nocapture
```

| FILTER | 结果 | 范围 |
|---|---:|---|
| session::recovery_continuity_tests | 7/7 PASS | 缺口/重启不被当前快照抹去、真实末笔成交与终态、改单关联 |
| learning_report | 7/7 PASS | 冻结预测/评分因果身份、重复记录、晚费、成熟标签 |
| release_calibration | 4/4 PASS | 固定原点不改变来源精度、整数纳秒 JSON 往返、旧训练格式拒绝 |

另执行：

```sh
cargo test -p mm-core --test safe_exit --locked --offline -- --nocapture
cargo check --workspace --all-targets --features offline-tools --locked --offline
cargo fmt --all -- --check
git diff --check
```

safe_exit 12/12 PASS；整树所有目标/offline-tools 编译 PASS；格式与差异检查 PASS。State20 fixture 使用当前 Rust State 实际 encode/decode 并比较 digest 后写入，未只改版本头。临时编码程序已删除。

`training_export` 单独 filter 返回 0 tests，**不计为通过的测试覆盖**；其必要严格格式和原点输入检查在 release_calibration 的4项内执行，所有目标编译覆盖调用方。学习报告早期三个 fixture 缺 completed_commands 导致失败，补齐当前必填 schema 并加入实际 archived model clock 后已重跑 7/7，通过结果为上表所列。

## 此前已执行的保护与部署检查

这些检查在后续固定原点迁移前执行，保留其时间边界，不冒充新 Linux/账户运行结果。owner 从原始工具记录恢复了确切命令和历史输出，没有为了补记录重跑。

```sh
cargo test -p exchange-connectors --features offline-tools --lib FILTER -- --nocapture
```

| FILTER | PASS 数 |
|---|---:|
| execution:: | 2 |
| watchdog:: | 5 |
| clock_check:: | 9 |
| service:: | 4 |
| binance_request_load:: | 7 |
| binance_account:: | 2 |
| driver:: | 3 |
| daemon::approved_config_tests | 2 |
| daemon::absolute_clock_tests | 1 |
| daemon::evidence_barrier_tests | 1 |
| daemon::stop_tests | 1 |
| daemon::public_authority_tests | 2 |

另5项为以下 integration filter：

```sh
cargo test -p exchange-connectors --features offline-tools --test connectors service_attempts_are_durable_and_unknown_debits_survive -- --nocapture
cargo test -p exchange-connectors --features offline-tools --test connectors independent_process_fencing_clock_has_shared_origin -- --nocapture
cargo test -p exchange-connectors --features offline-tools --test adapter_boundary production_adapter_uses_one_durable_encoder_and_bound_query_rules -- --nocapture
cargo test -p exchange-connectors --features offline-tools --test egress_cli standing_halt_file_refuses_query_capture_serve_and_watchdog -- --nocapture
cargo test -p exchange-connectors --features offline-tools --test egress_cli serve_under_environment_proxy_is_refused_before_wal_creation -- --nocapture
```

上述39+5共44项；早期 Session 失败不包含其中，egress采用修复 fixture 后重跑的结果。原始历史输出提取保存在本机 `/private/tmp/mm-recorded-protection44-20261116.log`。

Python 固定输入检查：授权18、manifest12、配置schema25，实际输出分别为 `authorization fixed invariants passed: 18`、`manifest fixed invariants passed: 12`、`fixed generator/schema checks passed: 25`。当时使用内联 `python3` 执行，原脚本与历史输出分别恢复为 `/private/tmp/mm-recorded-authorization-18-20261116.{py,log}`、`mm-recorded-manifest-12-20261116.{py,log}`、`mm-recorded-generator-schema-25-20261116.{py,log}`；恢复文件不是新的执行结果。生产路径为 deploy/bin/mm-release-manifest.py 与 mm-mkconfig.py。

## 不可关闭的剩余项

| Issue | 仍未闭合的最终验收 |
|---|---|
| #55 / #96 | 任意真实连续观察密度/过滤误差、一般终态早于逐笔成交与批次通知律、完整动作与参数的真实统计支持 |
| #110 / #56 | 连续 t/X/b/r 的可计算认证、事件复核 timing 与候选外 scope gap、完整合法多层动作及一般数值误差；有限模型证明不能覆盖全部问题 |
| #58 | 同 K 隐藏路径首次风险、强平/ADL、跨 Funding 和一般失联/失败处置 G_g；真实费用/经济归因证据 |
| #54 / #108 | 最新目标程序在获授权账户上的实际核账、保护、远端在途 UNKNOWN、费用与账户模式持续变化验收 |
| #109 / #111 / #112 | 最新源码/合格完整 ModelRelease 的 Linux 构建与真实 Shadow，Receive→Proposal P99.9、内存/目录规模、告警及保护恢复实测 |
| #91 | Dense诊断等遗留计算边界的最终收敛；不因清理删除仍需保护/恢复能力 |
| #107 | 上述代码、数学、统计、执行、目标机与经济证据整体闭合 |

本轮未创建真实账户/资金委托，未执行 Real、学习订单、服务器安装/重启或发布切换。目标 SSH 访问问题已经解决，但现有主机无构建工具链且公开流已过载，不等于具备新完整模型的 Linux 验收条件。真实市场规律、统计支持和经济表现无法由固定输入测试生成；未提供的证据继续 Unknown/NotVerified。所有相关 Issue 保持开放。
