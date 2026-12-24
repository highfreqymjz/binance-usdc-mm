# 东京 SOLUSDC 公开前瞻研究

2026-12-21 UTC 20:38:34 至 20:43:43，公开采集时长 300 秒，另含初始化和落盘。Rust 研究版本 1a589f0b4d52c0f87cae27212928b7c1de70d9d0。research.patch 为此基础上的本地修改。未启动交易。SHA256SUMS 为东京二进制及两个采集脚本的摘要，包内不包含可执行程序或配置。capture.tar.gz 是本轮采集的研究输入和日志，包含精简行情字段和可见时间，不含原始深度全量包。

解开 capture.tar.gz 后，使用 Python 3 和 NumPy 在此目录运行 python3 -B study_comparison.py . > selected.json，固定期限另加 --probe-ms 50、100 或 250，保存到同名数字 JSON。readout.py 汇总各文件。diagnose.py 在仓库中以 PYTHONPATH 指向仓库根目录运行，生成 selected_rows.csv，索引时间以纳秒整数保存。m 是 M1，x 是 M2，j 是组合模型，y 是结算变化，keep 为贪心非重叠选择。未支持项留空。

M1 和组合模型仅用预测时刻已可见的成熟标签，M3 用首个可见的衰减向量和可见事件。固定期限和实际期限各自独立评分。total.incremental 只比较组合预测可用起点。total.common 为四模型交集。selected_attribution.terms 包含四个平方项和六个带符号交叉项，signed_mse 将各交叉项平分。缺失动态响应的行不参与分解。adverse 的公开消耗量不是本人排位成交，事件预警采用交易所时间并排除接收时序不清的记录，仍可能受时钟偏移影响。历史异常点复核不计入本轮。
