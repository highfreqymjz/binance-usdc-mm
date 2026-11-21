# 从真实快照冻结诊断模型

诊断冻结包用于复核快闭环看到的原始输入和动作，记录 Release、水位、延迟、拒绝原因以及 Send/Fill 计数。自身成交校准需另行关联获准的账户证据。

在与不可变工具 release ABI 匹配的 Linux 上，从本仓库运行。输入须是同一真实运行的只读快照：服务配置及官方规则、完整 Core/Evidence WAL（含所有续段）。资金与 T/g 必须来自既有委托，执行延迟必须实测。该工具不会猜测先验，也不会获取或验证操作者自报数值的真实性。

```sh
python3 deploy/bin/mm-freeze-diagnostic.py \
  --tool-release "$TOOLS" --source-commit "$SOURCE_COMMIT" --tool-manifest-sha256 "$MANIFEST_SHA" \
  --service "$SERVICE" --mandate "$MANDATE" --core-wal "$CORE_WAL" --evidence-wal "$EVIDENCE_WAL" \
  --execution-latency-seconds "$MEASURED_LATENCY" --maximum-bytes "$INPUT_LIMIT" --out "$NEW_DIRECTORY"
```

只有 `verified.json` 存在才算流程成功；失败目录仅供诊断，不续写。核心产物为 `release.json`、`joint-support.jsonl`、`calibration-report.json`。支持报告首行的 binding、memory_bindings、hypotheses、physical_and_delivery_law、mark_wealth、risk_budgets、observation_map 等字段描述该 Release，逐模式/流的 field 和 channel 行补充强度与观察通道。区分已拟合项、保留先验及 no_data；不能从字段存在推断统计资格。不能用该清单声称 Real 准入、QVI 已运行或已证明域外路径风险。
