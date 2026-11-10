# Agent 工作要求

开始前阅读 `docs/AGENT_COORDINATION.md`、`docs/COLLABORATION.md` 和 `docs/FINAL_SYSTEM_DESIGN.md`。

本目录由统筹者维护。实现 agent 必须先在当前 GitHub 任务评论认领，再创建独立 worktree；不要修改本共享目录或沿用旧架构分支。

一个任务一个分支一个 PR。声明精确文件归属、基准 SHA、接口依赖和验收命令；共享接口先协调。不得通过复制旧 crate 恢复已删除的生产入口。不得宣称尚未执行的测试或真实连接已经通过。

任务入口：`docs/AGENT_COORDINATION.md`。统筹者负责安排和审核协调，其他 agent 负责实现。


执行前按最终设计1.2的文档职责读取，目标流程见1.3。TODO及交接模板只在AGENT_COORDINATION维护，计算完整性按最终设计16.3逐项核对，阶段门按16.4。历史审查/日志不是实现指令；发现冲突先交统筹裁决。禁止以mock、手工control注入或文件存在作为生产链路完成证据。
