# P2 公共报价时间外预测评价

> 历史归档。下文保留当时的版本、命令与实测结果。当前目标见[最终设计](../FINAL_SYSTEM_DESIGN.md)，实现进度以[实现状态](../IMPLEMENTATION_STATUS.md)为准。

2024-01-15 UTC，Binance USDⓈ-M BTCUSDC 永续，单一历史日。预定以当天 12:00 UTC 切分，预测未来一秒中间价的方向。评价单位为同一交易所事件时钟上的相邻两秒，两秒均有最优报价。模型只拟合上午的成熟样本。下午分数仅描述这一观察条件下的历史表现。

## 数据来源和覆盖

工作区历史证据包含真实 BTCUSDC Shadow 数据的 WAL 清单、摘要与哈希，未找到可重放的原始段或当前已验证的 ModelRelease。此次经审批从 `data.binance.vision/data/futures/um/daily/bookTicker/BTCUSDC/` 下载 `BTCUSDC-bookTicker-2024-01-15.zip` 和同名 `.CHECKSUM`，保存于本地 `data/p2-public-book/`。官方 ZIP 的 SHA-256 为 `569f5b40660ac02d88480cfd60ec62e0bb166479f6f5cdadf347312f0c8a6254`，`shasum -a 256 -c` 通过。单一 CSV 成员 104,294,879 字节，SHA-256 为 `f18033af9f7c633ae34b8aabb82a0b3051cb3318fb494a00ad144b1fe8d43c80`。CLI 校验 CSV 内容、文件名、合约、日期、时钟与更新顺序。

首末事件为 00:00:02.764 和 23:59:59.791 UTC，更新 ID 为 3831604746626 至 3836497700817。交易所 `event_time − transaction_time` 在全部 1,109,507 条上均值 7.356 ms，最大值 1,367 ms。本机接收延迟未知。更新 ID 只验证严格递增。空秒没有前向填充，空秒可能来自无更新或缺采。

| 分母 | 训练 00:00–12:00 | 留出 12:00–24:00 |
|---|---:|---:|
| 报价记录 | 435,010 | 674,497 |
| UTC 秒 | 43,200 | 43,200 |
| 原点秒无报价 | 10,798 | 8,254 |
| 原点有报价，下一秒无报价或越过分区边界 | 6,235 | 5,034 |
| 成熟配对 | 26,167 | 29,912 |
| 跌 / 平 / 涨 | 4,813 / 16,678 / 4,676 | 7,096 / 16,058 / 6,758 |

## 冻结和评分

冻结版本 `um-bookticker-mid-direction-1s-v1`，指纹 `a43e26eaea0fe06a1e8dbecb7bc690b6c8be8f249fc224b84c91766cf7e5d322`。完整训练计数在伴随 JSON 的 `frozen.counts`。每个状态用 `(方向计数 + 1) / (状态样本数 + 3)` 预测跌、平、涨。第一组共用一个状态。第二组取收盘时刻 Microprice 减 Mid 的符号，等价于最优买卖量差的符号。第三组用原点秒内逐更新累计的 L1 OFI 符号，缺秒后重置相邻报价差分。所有未来标签均取下一秒最后一条报价的 Mid。跨切分配对排除，留出标签不参与拟合或更新参数。

| 公共 baseline | 平均负对数似然（nat） | 多类 Brier（各类平方误差之和） | 同一成熟分母 |
|---|---:|---:|---:|
| 无条件方向频率 | 1.032517 | 0.619646 | 29,912 |
| Microprice 相对 Mid 的方向 | 1.014948 | 0.611003 | 29,912 |
| L1 OFI 方向 | 1.006499 | 0.605597 | 29,912 |

OFI 在这一个留出段两项平均损失最低。用于校准复核的每状态实际方向计数在 `scores[].observed_by_state`，可与训练计数恢复的概率逐格比较。Mid 和 Microprice 的点预测 MAE 分别为 2.075237 和 2.084664 USDC/BTC。训练期绝对 Mid 变动的第 95 百分位为 7.25 USDC/BTC，留出段覆盖 27,444 / 29,912（91.75%）。上述点误差和覆盖率使用同一批成熟配对。

## 当前 release 的 QR-Hawkes 公共分量

**NotVerified，兼容的已评分区间 0，事件概率、强度与 NLL 均无观测分数。** 本地核查到的软件发布清单缺少绑定的 `model_release_sha256`，缺少可复核的训练截止水位、该版本的参数、公共观测映射和起始后验。即使取得一个较晚拟合的 release，也须检查其训练水位先于相应留出段。

`joint/hawkes.rs::Memory::{rates,integrated_rate}` 描述给定特征和记忆下的潜在事件强度。单档最优报价的变化无法区分成交消耗、撤单、价位切换和批内多个事件，也无法反推出事前激发记忆。源码在 `exact_nll` 入口要求公共观测通过边缘观测模型。验证生产分量需要与冻结 release 匹配、带接收时钟与证据水位的真实公共序列，以及该观测模型给出的事前概率或得分。此次 JointOutcome、Own Fill 和经济资格均为 NotVerified。

## 离线接口与复核

在仓库根目录运行。汇总 JSON 包含来源、冻结参数、分母和分数。加 `--rows` 输出 JSONL，每个有报价的留出原点一行，携带 symbol、CSV 和冻结指纹、预测与成熟时间、三组概率、事前状态和可空的成熟标签。时间为 UTC Unix 毫秒，`decision_ms` 是原点桶的右开边界，`maturity_ms = decision_ms + 1000`。`twice_mid` 以 `2 × Mid × 10^8` 编码，方向按跌、平、涨排列。该离线入口不需要服务或账户配置。

```sh
cargo test --locked --offline -p exchange-connectors --no-default-features \
  --features offline-tools --lib prequential::public_book::tests
cargo run --locked --offline -p exchange-connectors --no-default-features \
  --features offline-tools --bin exchange-offline -- \
  --venue binance --symbol BTCUSDC --maximum-bytes 105000000 score-public-book \
  --csv data/p2-public-book/BTCUSDC-bookTicker-2024-01-15.csv \
  --csv-sha256 f18033af9f7c633ae34b8aabb82a0b3051cb3318fb494a00ad144b1fe8d43c80 \
  --split-ms 1705320000000
```

## 公共主动成交流的生产 Hawkes 记忆与积分评价

同日同合约官方 `aggTrades` ZIP 的 SHA-256 为 `3bb2b3562e9045aa57f3d7c579cd08dc873dd8900c9a9a197309fc5a1ce5d5f1`。官方 `.CHECKSUM` 校验通过。CSV 中 43,400 条聚合成交覆盖 00:00:03.104–23:59:59.292 UTC。聚合 ID 657625 至 701024 逐号连续，底层成交 ID 范围也相邻。`is_buyer_maker=true` 识别主动卖，其余有效 `false` 识别主动买。

观测单位为每交易所毫秒、每方向有无到达。同侧同毫秒的多条记录合并一次，累计实成交量作记忆更新的 mark，双侧同时出现保留两侧。假设每个毫秒内两侧的到达由桶前历史给出条件独立概率，桶内不激发。调用生产 `hawkes::Memory::integrated_rate_enabled` 得到每侧积分强度 I，出现侧用 `1-exp(-I)`，未出现侧用 `exp(-I)`。连续空桶通过生产 `integrated_rate` 合计无到达风险，含末笔至 UTC 日终。桶末调用 `advance` 和 `excite`。这给出聚合观测下的归一化概率。分数覆盖到达方向和沉默时段，成交大小只作为已观察历史。

上午以零记忆起步，对两侧常数到达率作拟合。预设衰减率候选 1、10、100 每秒，同侧激发候选 0、0.25、0.5、0.85，跨侧系数为 0。各候选用训练期每侧占用频率和已观察 mark 作基准率矩匹配，按训练总 NLL 择优。冻结模型 `um-aggtrade-side-ms-hawkes-v1` 指纹 `ef342645959333282dcc76739f4657c4fcd5b0a3d87c22d7cd43080641fe23b5`，选中 β=10/s、同侧激发 0.5、mark 尺度 0.01 BTC，主动卖/买基准率约 0.089327/0.090912 每秒。午间继承训练记忆，此后只按已发生的成交更新记忆。该公共实验拟合了常数基准强度与成交量加权自激，已批准 release 的队列特征、参数和后验仍待独立评价。

| 分母 | 午夜至中午训练 | 中午至午夜留出 |
|---|---:|---:|
| 暴露毫秒 | 43,200,000 | 43,200,000 |
| 原始 aggTrade 行 | 18,318 | 25,082 |
| 至少一侧到达的毫秒 | 11,335 | 16,106 |
| 主动卖侧到达 / 主动买侧到达 | 5,608 / 5,732 | 7,904 / 8,218 |

| 冻结模型 | 留出总 NLL（nat） | 平均 NLL / 暴露毫秒 | 其中空桶 NLL |
|---|---:|---:|---:|
| 恒强度 Poisson | 155,441.150108 | 0.003598175 | 11,336.516239 |
| 公共成交 Hawkes | 137,297.074018 | 0.003178173 | 12,972.919206 |

在 43,183,894 个空毫秒上，Hawkes 的损失较高。对有成交的毫秒改善更多，总 NLL 降低 18,144.076091 nat。完整来源、冻结参数及拆分损失见伴随的 `2026-11-20-p2-public-trades.json`。独立标量积分从 CSV 重放，两个留出总 NLL 与 Rust 输出各相差小于 0.000001 nat。

```sh
cargo run --locked --offline -p exchange-connectors --no-default-features \
  --features offline-tools --bin exchange-offline -- \
  --venue binance --symbol BTCUSDC score-public-trades \
  --csv data/p2-public-book/BTCUSDC-aggTrades-2024-01-15.csv \
  --csv-sha256 80c23377c2ccf351b00edd4f043fd122be516d9aa71af206b596e1f4a04220f7 \
  --split-ms 1705320000000
```

## 构建与定向验证

两个离线命令均实际执行。为隔离共享树的其他并发编辑，最终取本轮已编译的本地源快照（工作区基线 `df8d431d208f3f701ed3912981aedecf006d5be4`），叠加本次离线代码构建，位置为 `data/p2-public-book/p2-source-epr0_cn0/`。生产 `joint/hawkes.rs` 的 SHA-256 为 `cf0c6f48093eef8c4c86bdf85ecd340829ac02e9a258b3a1fbaf88a22a537c74`。五项定向测试覆盖分区泄漏、空分母、来源与序列拒绝、OFI、同毫秒双侧先评分后激发及末段无成交暴露。盘口逐行输出共 34,946 条，复算 29,912 个成熟标签上的三项平均 NLL 与汇总一致。整合后在共享工作树执行 `cargo check --locked --offline --workspace --all-features --all-targets` 通过，`cargo test --locked --offline --workspace --all-features --lib` 通过 32 项，其中 `exchange-connectors` 11 项，`mm-core` 21 项。
