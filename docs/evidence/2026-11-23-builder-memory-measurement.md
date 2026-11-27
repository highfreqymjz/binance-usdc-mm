# 2026-11-23 完整生命周期构建的分阶段内存实测（东京主机）

> 历史归档。下文保留当时的版本、命令与实测结果。当前目标见[最终设计](../FINAL_SYSTEM_DESIGN.md)，实现进度以[实现状态](../IMPLEMENTATION_STATUS.md)为准。

范围：按 #mm-status 2026-11-23 Jacky 的建议，不换主机，先测 `model-build` 各阶段的内存与耗时，再去掉重复分配。**不含**模型安装、QVI 决策或任何收益结论。

## 环境与输入

- 主机：AWS Lightsail 东京，2 vCPU / 1.9 GB，无交换（编译时临时挂过 3 GB 交换文件，只给编译单元用，复算前已撤掉）。
- 数据：shadow-i 的 Core WAL 与学习器检查点（只读）；请求切点 393537，chain hash `764d9441…c1347`，epoch 0，shadow=true。配置为当时已退役的研究配置，未缩小。该配置已从交付树移除。
- 运行：测量学习器在临时 systemd 单元中运行，`MemoryMax=1200M`、`MemorySwapMax=0`、`PrivateNetwork`，shadow-i 目录只读；学习器状态是原目录的副本，经 `BindPaths` 挂到原路径（学习器合同指纹含该路径）。
- 二进制：主机上编译，`CARGO_PROFILE_RELEASE_{CODEGEN_UNITS=16,LTO=off,DEBUG=0}`（mm-core 用正式 release 配置编译需要 >1.1 GB）。只改编译方式，不改程序语义。
- shadow-f 全程运行，未受影响。

## 结果

| 阶段 | 耗时 | 内存 | 计数 |
|---|---|---|---|
| DatasetDecode | 451–463 s | 峰值 553–558 MB，结束 276–280 MB | 12 序列、73 715 记录、74 147 收据 |
| HawkesFit | 33–40 s | +7 MB | — |
| GraphClosure | 见下 | 见下 | 见下 |

学习器主进程（f0f1bcd1 基线）：平时 478 MB（72 180 条窗口记录）；准备并发送构建任务时到 911 MB，任务释放后 glibc 不归还，保持 875–911 MB，子进程进入 GraphClosure 时只剩约 40 MB。3db2a35b 之后：发送后降到 275 MB。

GraphClosure，草稿全量保留时（3bf5c152）：

| RSS | 发现模式 | 展开模式 | 物理 | 本地 | 动作 | 回执进度 |
|---|---|---|---|---|---|---|
| 424 MB | 11 797 | 2 523 | 31 160 | 16 193 | 5 580 | 1 396 |
| 968 MB（被杀） | 36 909 | 11 199 | 177 065 | 72 645 | 13 310 | 13 802 |

约 2.4 KB/草稿。f41d59d4（只保留模式、写程序时重新生成草稿）之后：157 505 个模式时子进程 556 MB，随后报 `reachable catalog capacity 200000 exceeded; closure incomplete`（`joint.options.maximum_states`）。

模式来源（b57e6591，156 844 个模式时）：本地执行 107 952（69%）、终结目标命令 23 258（15%）、物理事件 11 606、动作 9 609、回执进度 4 418。已展开模式按在途命令数：0/1/2/3/4 条 = 5 / 83 / 894 / 8 217 / 56 479（86% 为满 4 条）。

## 结论

- 内存放大已确认并修复：每模式一份 Hawkes 参数（da22b13c）、glibc 不归还已释放内存（3db2a35b）、草稿价格为稠密仿射式（dc68b676）、全部草稿同时驻留（f41d59d4）。
- 根本问题不是内存：配置的 4 条在途命令各自独立经过 Waiting/Prepared/Attempted/Unknown/Abandoned，组合使可达执行模式超过 200 000 且远未闭合。驱动会先发安全命令、按各自到期判 Unknown，这些交错状态在真实 Core 中可达，不能当作无因果前驱删除。
- 照现有增长，完整静态图为数十万模式、上千万转移；写程序时每条转移还带 d×d 稠密 reset（d=18，约 2.6 KB）。任何合理主机都放不下。需要设计层面改为按当前状态按需展开并给出可证明的剩余值界（Jacky 第 3 条），由设计负责人决定。

## 未验证

- f41d59d4 的重新生成路径（`ReachableGraph::drafts`）在本次运行中未被执行到（闭包未完成）；只做了 `cargo check`。目标不在闭包内时会报错，不会静默。
- 正式 release 编译配置（thin LTO、单代码单元）下的内存与耗时：NotVerified。
- ProgramBuild 之后各阶段：未到达，NotVerified。
