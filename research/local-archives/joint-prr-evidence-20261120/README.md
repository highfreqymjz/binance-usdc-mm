# 联合 PGF 与 stationary CME/FSP 核查证据

本地基线为 `cea587289403ff58b4c6481720e055dce9e8a071`。源码尚未提交或推送。工作区包含其他 agent 的 connector 和文档清理，完整差异保存在 `workspace.patch`。两个新增源码文件保存在 `new-source`。重建基线时需一并使用这些文件，`workspace-inputs.sha256` 记录实际工作区 Rust 与 Cargo 输入身份。

`check/src/main.rs` 是仓库外的一次性确定性核查程序，依赖当前工作区的 mm-core。Release 输出保存在 `joint-prr-check-release.log`，Debug 输出及两种编译配置原始输出分别保留。`metadata.json` 记录平台、工具链和 schema 身份。

## 重新执行

```sh
CARGO_TARGET_DIR=/tmp/joint-main-integration-target cargo run --release --offline --manifest-path '/Users/jackyzhang/Desktop/high freq/joint-prr-evidence-20261120/check/Cargo.toml'
```

请先核对工作区输入 hash。源码发生变化后产生的运行属于新证据。

## 结论边界

已核查 2/4/8/16 因子的持久化首达与完整剩余计数分布、共同隐藏原因和 θ 混合、连续16次公共消息 conditioning、极端参数显式拒绝、stationary CME/FSP 与 first-hit 解析参考。输出包含绝对差、接收后计数质量相对差及质量守恒误差。

当前为 NumericallyChecked。导数根和求积尚缺严格区间认证。一般连续 Hawkes/Gaussian 联合后验、完整消息 likelihood、连续路径风险和同策略终端价值累计误差仍未闭合。数据未包含 Linux Shadow、生产延迟分位数或 Real 交易资格。此前转述的300组和4.44e-16未在本轮重现。

本地单次计时受冷暖和系统负载影响。无默认特性编译存在 connector main.rs 的 create 函数未使用警告。
