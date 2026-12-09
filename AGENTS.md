# AGENTS — R4 实施入口

先读 [唯一数学规范](docs/FINAL_SYSTEM_DESIGN.md)、[权威不变量](docs/SYSTEM_INVARIANTS.md) 和 [实施/验收](docs/IMPLEMENTATION_STATUS.md)，再读当前 Issue。2026-12-09 UTC 经济与计算可行性最终修订取代所有旧数学合同、Issue 历史评论和半成品；历史只用于取证。目标是实际生产闭环，不是新增架构。仅 Trader 权威写者，Watchdog 独立保护，无风险或部署授权变化。

A0 为唯一集成负责人，独占共享 engine/snapshot 接线；A1 #407 拥有预测接口、kernel 条件流量联合行；A5 #410 拥有 reward/mark_risk/quota/risk/terminal；A6 #409 拥有 market/execution/Hawkes/Trader 内 lifecycle 的预测及反馈（与 A1 冻结接口）；A2 #407 拥有 inventory 中心化增量均匀化及相容价值发布；A3 #407 拥有 select 正 B 联合评分及默认直接枚举；A4 #409 接入非阻塞发布/性能（select 移交后）；A7 #408/#411 独立核对，实际删除由文件所有者负责。

顺序：A0 证据接口→G1（#409/#410，真实数据经济地图）→G2（#407/#409，容量/快慢约化/枚举实测）→A5/A6 条件原语→A1 联合行→A2 同一价值与策略→A3 生产评分→A6 反馈/A4 性能→#411 删除→#408 生产资格；G1/G2 经证据审阅才全面接管；闸门所需最小原语和解析纯数值函数可先开发，非冲突原语可并行。没有数据报告 Insufficient，不启动 Real 或假模拟。一个文件一个写者，一个任务一个独立 worktree；不能共享可写 checkout、把假值接生产或直接宣布完成。先用真实接口/小解析 fixture 核对，完成整条依赖后再验证生产路径。PR 给出 SHA、公式/单位、调用链、数学反例、编译测试、删除及缺口；状态页只记录现状。不是通过部署来发现源码错误。真实经营研究与生产资格分开；维护者明确批准后才部署/发单，不更改风险授权。完整测试不等于盈利。
