# 实现状态与实机证据

本页只记录 R3 连续做市合同的交付状态；唯一算法见 [FINAL_SYSTEM_DESIGN](FINAL_SYSTEM_DESIGN.md)，验收见 [MATHEMATICAL_ACCEPTANCE](MATHEMATICAL_ACCEPTANCE.md)。历史状态/旧计划见[固定版本](https://github.com/highfreqymjz/binance-usdc-mm/blob/602eaac4d4ca781d3ccdc05b99d561e25af8f493/docs/IMPLEMENTATION_STATUS.md)及 GitHub 记录，不是当前任务。最新审阅基线 [602eaac4 / #592](https://github.com/highfreqymjz/binance-usdc-mm/commit/602eaac4d4ca781d3ccdc05b99d561e25af8f493)（2026-12-02 23:17 UTC）。本次为文档同步，不声称新生产代码已验收。

## 当前阻塞与唯一依赖

| 阶段 | Issue / 实际交付 | 状态 |
|---|---|---|
| M0 | #409 K0/K8 唯一权威事实、非阻塞快慢路径、持久化/恢复/资源 | 部分实现；同版负载未验收 |
| M1 | #407 K1–K4；#409 公共更新接口。真实条件标记/冲击响应、有效 FIFO、命令与联合点经济核 | 首要数学阻塞，不能用区间中心/均分代替 |
| M2 | #407 K5–K6 固定参考 SMDP、局部日历及真实 U | 代数与部分实现已有，输入/发布/有限期/队列未验收 |
| M3 | #407 K7/K8 共享价量前缀、实时 Keep/Cancel/补单、真实 Diff 与发送 | #587 已恢复当前切面候选评分；最终共享/持续经营未验收 |
| M4 | #409 K8 最小私有执行校准，与 M2 按冻结接口并行 | 不学习策略；实际评分消费者未验收 |
| M5 | #410 K9 资本效用和实际责任授权/接管 | 等待批准和接管 |
| 贯穿 | #411 每个接管的旧入口/重复计算/旧文档退役 | 未完成 |
| 最终 | #408 同版数学、持续报价性能、真实经营和安全 | NotVerified；无新部署许可 |

M0 与 M1 可在不重叠文件并行；M2 依 M1，M3 依 M1/M2 与必要 M0；M4 接口在 M1 冻结，M3 后验收真实消费；M5 获批接管，#411 贯穿；#408 只在源码/数学合同完整、维护者批准实际 release 后验收。不要先部署阶段模型以寻找尚未实现的数学缺陷。

## 已知证据及待复核

- [负责人 22:15 UTC 回复](https://github.com/highfreqymjz/binance-usdc-mm/issues/485#issuecomment-7360219786) 接受冻结策略绕过实时评分的六项问题，并报告阶段版本未部署、旧实例平仓无单；这不是最新服务器直读。
- [21:50 UTC 报告](https://github.com/highfreqymjz/binance-usdc-mm/issues/485#issuecomment-7359773622) 当时权益49.747 USDC、零持仓/挂单、CPU steal约63%、public ingress overload；旧版现场不能证明最新代码的能力。
- [#587](https://github.com/highfreqymjz/binance-usdc-mm/pull/587) 接回当前 cut 的 point review law 评分；[审计](https://github.com/highfreqymjz/binance-usdc-mm/issues/407#issuecomment-7360874580) 定位该基线全域几何/逐候选核、双腿及有限期近似问题。#588–592 修改 select/engine/session，其中 #592 增加 slow Core commit 阶段日志；未在本次逐行验证全部改动，原缺陷是否已修复需在最新源码按 K 验收，不重复宣称已修复或仍存在。
- [#408 高频验收](https://github.com/highfreqymjz/binance-usdc-mm/issues/408#issuecomment-7360881772) 的完整要求已归入正式数学与经营验收。最新真实部署身份、覆盖、补单、净收益和 P99 无独立证据。

## 交接（负责人维护）

每轮写明 owner、base SHA→PR、目标 K、输入输出/实际消费者、证据与通过项、覆盖/资源/数学误差、遗留删除、未完成与下一操作。当前优先 M1 与不冲突 M0；共享曲面接口冻结后可开发 M2/M3，但不能以伪点律或旧快照宣称接管。记录 CPU 积分/steal 与内存压力分别归因。现有证据日志按日期归档；不得把历史结果或研究假设复制为当前实现。最终真实性能/经营证据以 #408 同版为准。
