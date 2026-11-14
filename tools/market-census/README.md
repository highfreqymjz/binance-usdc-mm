# 币安公开行情录制

在允许连接币安的采集主机运行。REST 普查用于筛选产品，逐事件录制用于盘口重建、模型诊断和历史回放。从本目录执行，显式指定产品、数据源和输出目录。

```sh
python3 collect.py --venue binance --symbols BTCUSDC --hours 1 --out ./data/census
python3 record_l2.py --bn BTCUSDC --duration 1h --out ./data/l2
python3 l2book.py report ./data/l2
```

### Binance USDⓈ-M 来源（`bn` 和 `bm`）

默认录制 BTCUSDC；用 `--bn BTCUSDC,ETHUSDC` 或 `--bn default`（BTCUSDC、ETHUSDC、SOLUSDC、XRPUSDC、BNBUSDC、DOGEUSDC、BTCUSDT、ETHUSDT）开启。**这台 Mac 访问 Binance 返回 451，不要在这里运行**；只在允许连接 Binance 的服务器上用。不带密钥。

- WebSocket 分两条连接，记成两个来源：`bn` 连 `wss://fstream.binance.com/public/stream`，每个品种订阅 `@depth@100ms`、`@bookTicker`；`bm` 连 `wss://fstream.binance.com/market/stream`，订阅 `@aggTrade`、`@markPrice@1s`。各发一条 `SUBSCRIBE`，期望 1 个确认（`{"result":null,"id":1}`）；其他回复记为 `sub_error`。`bm` 检查每个品种的 aggTrade id `a` 逐条加 1，跳号写 `gap`（`kind=agg_trade_id`）。
- 连续性：每条 `depthUpdate` 的 `pu` 必须等于同品种上一条的 `u`，否则写 `gap`（`kind=depth_pu`），并请求新快照。重连后从头计算。
- REST 深度快照（`/fapi/v1/depth?limit=1000`）由一个后台线程取：每条连接第一条增量之后、每次缺口之后，以及每 `snap_every_s`（默认 900 秒）一次。成功时写 `snapshot` 标记，带品种 `s`、取回时刻 `sw`/`sm` 和原文 `body`；失败写 `snapshot_failed`，30 秒后重试。
- 交易所时间：`data.E`（毫秒），用于接收延迟；`depthUpdate`、`aggTrade` 参与延迟重连判断。

`l2book.BNReplay` 按官方文档“How to manage a local order book correctly”重建盘口：盘口无效期间的增量先缓存；`snapshot` 标记（lastUpdateId = L）载入盘口后，丢掉 u < L 的增量，第一条处理的增量必须 U ≤ L ≤ u，否则记 `bridge` 并等下一个快照；之后每条 `pu` 必须等于上一条 `u`，否则记 `gap`；数量是绝对值，0 删除该价位。盘口有效时到达的周期快照不用于重建，只作为 `check` 事件：若最后处理的 u 恰好等于它的 L，就逐档比较。`connect`/`disconnect`/`clock_jump` 让所有盘口失效。

为什么分两条连接：2026-11-13 的服务器样本 `bn-20261113-03-r1794538881`（5.2 分钟，8 个品种）是用旧版在 `wss://fstream.binance.com/stream` 上一条连接订阅全部四种流录的，订阅得到了确认，但样本里只有 `depthUpdate` 和 `bookTicker`，**没有一条 `aggTrade` 或 `markPriceUpdate`**。官方文档的盘口流页面只列出 `/public` 路由；仓库生产代码（`crates/exchange-connectors/src/lib.rs` 的 `public_websocket_routes`）按文档把 aggTrade 和 markPrice 放在 `/market`。改成两条连接后**还没有在实网上验证**，第一次在服务器上运行时先确认 `bm` 文件里确实有这两类消息。盘口用 `BNReplay(iter_records(root, "bn"))` 重建；成交和 mark 在 `bm` 文件里。
