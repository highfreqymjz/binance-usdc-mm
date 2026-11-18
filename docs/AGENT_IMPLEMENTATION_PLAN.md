# 文件所有权与交接

Issue 编号是验收维度，不是十二个可并发改代码的 Owner。轮次及关闭表只见[交付合同](CERTIFIED_QVI_IMPLEMENTATION_ROADMAP.md)。

|唯一写者|路径|Issue 对应职责|
|---|---|---|
|A|`crates/mm-core/**`、`docs/MATHEMATICAL_ACCEPTANCE.md`|#96 联合核、#110 QVI、#58 财富/风险、#56 证明与反例；#54 的 Core WAL/恢复也归 A|
|B|`crates/exchange-connectors/**`、`deploy/**`、`examples/**`、`docs/OPERATIONS.md`|#55 因果输入、#108 账户/请求、#54 执行保护、#109 Reactor、#111 证据、#112 部署|
|串行集成者|其余共享文件、workspace 清单、Issue 与发布记录|#107 统一合同及关闭，#91 按路径协调去重；清理不是新一轮交付|

开工分别从核对过的 main 建分支。先比对重叠 Draft，不批量合并或删除。跨界 API 由 A 冻结字段、单位、错误和失效语义并合并，B 从更新的 main 消费；不从对方分支堆叠 PR。每轮结束由集成者判定通过或列缺口，不能围绕相邻 Unknown 自动开启下一轮。#56 的证明需经非作者复核，不把实现者自检称独立审计。
