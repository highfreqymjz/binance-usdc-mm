# 成交归因与公开研究操作说明

数学和生产权限以 [最终设计](FINAL_SYSTEM_DESIGN.md) 为准。

订单代际由 engine/decision_commit.rs 冻结。engine/fill_attribution.rs 和 engine/realized.rs 关联真实成交及可识别端点。迟报不能覆盖当前代际，缺少归因不妨碍真实账务。成交后的残差、持仓时长和 Markout 仅供统计。verification/fill_markout.py 独立计算多期限诊断，分别使用交易所时间、行情接收时间与本地观察时间。跨时钟不可直接相减，缺失端点不得补零。

## 隔离研究

使用 Node 22 及以上版本和 Linux 构建的连接器。CONFIG 为完整 ConfigFile JSON，包含匹配的合约单位、公开学习和模型策略。NEW_DIR 必须尚不存在。三个正整数分别限制传输超时、缓冲字节和单包字节。仅使用公开行情，live 是行情环境枚举。research 单独访问无签名的 /fapi/v1/time 获取真实时钟证据，不加载交易密钥，不恢复生产账本，不创建订单执行通道。

```sh
set -o pipefail
node verification/public_feed.mjs ETHUSDC "$TRANSPORT_TIMEOUT_MS" "$MAX_BUFFER_BYTES" |
  exchange-connectors --venue binance --environment live --symbol ETHUSDC --maximum-bytes "$MAX_PACKET_BYTES" research --config "$CONFIG" --output "$NEW_DIR" > "$REPORT_JSONL"
```

REPORT_JSONL 应指向独立的新文件。研究时钟记录管道读入时间，包含上游排队。断线后需要新快照。若订单簿失效并退出，该段不能拼接为连续观测。按基底和期限读取 fair_calibration，累计报告不可逐行相加。比较共同样本及中价发生变化的子集，同时披露总覆盖和缺失原因。公开消耗事件为事后标签，不能作为起点特征或真实成交替代。冻结版本后另取未参与选择的时段复核。

对同一研究进程的完整 JSONL 使用 `python3 -B verification/research_segments.py 300 < "$REPORT_JSONL"` 。300 秒为报告分段长度，不参与决策。第一条报告为计时起点，按报告终点分段，边界误差取决于报告间隔。最后一段可能不完整。基底变化或成熟计数回退时单独起算。快照之间若恰好跨基底，前一基底未记录的尾部不能恢复。单独比较 common、moving 和 study 三个样本集合，不能混用分母。公开消耗修正的 correction_skill 以同侧有历史估计的未调整残差平方和为分母。
