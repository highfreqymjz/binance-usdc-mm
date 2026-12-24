# 离线经营窗口分析

在 Linux 仓库根目录编译分析工具。它只从标准输入读取 NDJSON，按输入顺序为每个 operating_window 输出一条记录。它不加载交易配置或账户凭证。

```sh
cargo build --locked --release -p exchange-connectors --example operating_windows
cat /path/to/runlog-summary-*.ndjson | target/release/examples/operating_windows > windows.ndjson
```

只传同一批次的摘要分段，每个文件传一次。不要混入 debug 副本。工具不会去重或修复缺失窗口。损坏的输入会中止处理，先前已写出的记录可能只是部分结果。核账仍以 WAL 为准。

## 字段迁移

带有 values.operating_inputs_version = 1 的窗口和实时状态只保存下列派生指标的输入。依赖这些指标的报表应改读离线输出。没有版本号的历史窗口按原有字段输出，未知版本报错。

- 授权时间、双侧挂单、反向挂单和成交覆盖率使用对应纳秒数或计数，单位 ppm。分母为零时省略。
- Maker 成交速率和净财富变化率使用 money_atom_scale_18、成交额和交易财富变化。缺少换算依据或账务读取失败时省略。财富变化缺失时不推算收益。
- 有效市场份额、挂单份额和目标容量使用成交额、窗口长度及 diagnostic.required_atoms_per_second。行情存在缺口或未分类成交额时省略推算。诊断被截断或没有有效目标速率时省略目标相关指标。

每个窗口单独计算。不能通过平均窗口比率还原全程比率。运行中的状态快照仍负责提供原始计数、连接状态、账户证据、资源和时延数据。
