# 固定输入不变量夹具

这里的 JSON 只服务现有 Core、协议、账务、WAL 和恢复的确定性检查，不是生产模板、交易所模拟或策略回测。

- `binance-core-config.json`：固定的 Core/Connector 配置和本地 `account` 请求维度，用于检查状态机与持久化。
- `binance-execution-config.json`：固定的执行/应急策略，用于检查请求成本及保护合同。

真实配置由 `deploy/bin/mm-mkconfig.py` 根据官方响应和操作者显式政策生成。禁止复制这里的合成账户、费用或限额去运行服务。
