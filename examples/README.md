# 示例配置的使用范围

binance-shadow.json 描述当前无发送服务的配置形状，control-status-request.json 用于状态查询，binance-real.env.example 只列凭据字段。model-lifecycle.json 与 public-learning.json 中的参数只能用于识别当前源码接口。示例值不产生账户授权、参数识别或策略发布资格。

当前 model-lifecycle.json 中的 `reduce_cross_ticks: 2` 是旧生成器要求的固定穿价字段。字段随生成器迁移删除，最终减仓限价和数量由可成交深度、费用、延迟及可达库存计算。

最终配置从账户和实时规则生成合法域，另提供经营授权与工程预算。逐单复核、档数及订单量由 Learner 计算。生成器中旧目录、固定候选和离线工件依赖列入清理范围。[首次连接](BINANCE_FIRST_CONNECT_CHECKLIST.md) · [配置来源](../docs/CONFIG_AND_EVIDENCE_TRUTH.md)

实例的主动处置权限由独立授权提供；配置示例中的退出字段不能授予真实 Taker 权限。
