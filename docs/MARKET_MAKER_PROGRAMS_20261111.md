# 做市商 / 流动性计划调研（2026-11-11）

状态：调研记录，不是实现指令。数字全部来自各交易所公开页面，调研日为 2026-11-11；每家先由一名研究员查，再由另一名核查员逐条打开来源复核。查不到或对不上的列在各节“未能确认”里。费率和促销随时会变，使用前按来源链接复查。

没有登录任何账户，没有提交任何申请表。

## 结论

1. **币安合约有公开的做市返佣计划，可以凭成交量申请，最高返 0.5 bp。** 申请门槛是 30 日合约成交量 ≥ 1 亿美元，或 30 日现货成交量 ≥ 2,000 万美元，其它交易所的成交量证明也可以用。持续考核是每周 maker 成交占全站 USDⓈ-M maker 总量 ≥ 0.10%。日成交 2,000 万美元（30 日 6 亿）足够申请。
2. **币安 USDC 永续目前所有人 maker 费为 0**（促销，“直到另行通知”），普通账户 taker 费 4 bp。
3. **小账户入口是“新交易者起步包”**：注册不超过 180 天、API 交易占比过半、30 日合约量 1,000 万–5,000 万美元，审核通过即 maker 0 费，月量到 1 亿进入做市计划试用。该计划 2025-07 发布，2026-11 是否仍在运行未确认。
4. **各家公开返佣普遍在 0.1–0.6 bp，最高约 1 bp**（OKX 非前十大合约顶档、Bitget B 组顶档、dYdX 月量 2 亿、Gemini 衍生品月量 5,000 万）。没有一家公开给到 1 bp 以上且小账户够得着。
5. **返佣本身补不上实测缺口。** Kraken 公开行情普查（约 11 小时、75,034 笔，样本外）显示被动触价成交扣费前每笔约 −1.0 bp，按“价格穿过挂单价才算成交”的保守口径约 −2.4 bp。返佣只能叠加在一个扣费前不亏的策略上。币安自己的数字需要用币安行情单独测。

## 币安合约做市返佣一览

| 档位 | 每周 maker 占比门槛（全站 / 不含 BTC、ETH / 仅 BTC、ETH） | maker 返佣 |
|---|---|---|
| Tier 1 | 0.10% / 0.05% / 0.10% | 0.1 bp |
| Tier 2 | 0.20%（三条相同） | 0.3 bp |
| Tier 3 | 0.60% | 0.4 bp |
| Tier 4 | 1.50% | 0.5 bp |

新入选者前 4 周按 Tier 2 并免周考核；连续 3 周不达标移出，满 1 个月可重新申请。taker 费不优惠，按 VIP 标准。

## 各家对照

| 交易所 | 公开的 maker 返佣 | 准入方式 |
|---|---|---|
| 币安合约 | 0.1–0.5 bp | 成交量证明申请，按周占比考核 |
| OKX 永续 | VIP7 起 0.2 / 0.5 bp，顶档 0.5 / 1.0 bp（前十大 / 其它） | 申请制，按档对应 VIP 费率 |
| Bybit 永续 | 0.1–0.6 bp | 申请制 |
| Bitget 期货 | 入门 0–0.1 bp，顶档 0.5 / 1.0 bp | 申请制 |
| Gate 期货 | 现行数字未公开 | 申请制 |
| Deribit | VIP4 起 0.2–0.4 bp | 自动按档 |
| Kraken 期货 | 月量 2.5 亿起 0.3 bp，顶档 0.6 bp | 自动按档，或按 maker 份额的 LP 计划 |
| Hyperliquid | 0.1–0.3 bp | 自动，按 14 日 maker 占比 |
| dYdX | 月量 1 亿 0.7 bp，2 亿 1.1 bp | 自动按档 |
| Gemini 衍生品 | 月量 5,000 万起 1 bp | 自动按档 |
| Binance.US 现货 | 无返佣，maker 0 费 | 无门槛 |
| Kalshi 永续 | 无返佣，maker 0.6–5 bp | 自动按档 |
| CME、Coinbase Derivatives、Bitnomial、Crypto.com CDNA | 有做市计划，激励数字未公开 | 申请制 |

各计划的完整条款、官方条款中的地区与验证要求、来源链接见下文。


## 一、币安 USDⓈ-M 合约（主线）


### USDⓈ-M Futures Liquidity Provider Program（合约流动性提供者计划；现行版本 2025-11-03 起，“直到另行通知”）

- **产品**：USDⓈ-M 合约，USDT-M 与 USDC-M 永续都算。分母是全站 USDⓈ-M maker 总量，USDC-M 不单独考核。umMaker 页面写明覆盖 100 多个合约。
- **准入门槛**：申请门槛：30 日合约成交量 ≥ 1 亿美元等值，或 30 日现货成交量 ≥ 2,000 万美元等值，原文是 "on Binance or other platforms"，所以其它交易所的成交量证明可以用。没有写资产或保证金门槛，也没有 maker 占比门槛。持续资格看每周 maker 成交占比，三条满足一条即可：A）占全站 USDⓈ-M maker 总量 ≥0.10%；B）不含 BTC/ETH 交易对的占比 ≥0.05%；C）只算 BTC/ETH 交易对的占比 ≥0.10%。VIP Portal 申请页提示申请前要完成身份认证（KYC）并开启 2FA。
- **持续义务**：LP 公告只考核每周 maker 成交占比（周一 00:00 至周日 23:59 UTC），每周二约 04:00 UTC 调整费率。返佣在成交时即时结算。连续 3 周不达标会被移出，移出满 1 个月后可以重新申请。自成交不计入 maker 量；刷量、批量注册、自营对敲、操纵会被取消资格。公告没有写在线时间、价差或深度义务。但旧的 Market Maker Program FAQ（2026-01-02 仍有更新）写明，表现评估会看价差、挂单量、挂单时长和做市时间；VIP Portal 上无日期的旧表也有 Quote Ranking 列。实际审核会不会看报价质量，不能排除。
- **maker 费 / 返佣**：现行档位（公告 2025-10-30；umMaker 实时页 2026-11-11 复核数字一致）：Tier1 -0.001%（-0.1bp）；Tier2 -0.003%（-0.3bp）；Tier3 -0.004%（-0.4bp）；Tier4 -0.005%（-0.5bp）。USDT-M 与 USDC-M 相同。Tier2 到 Tier4 的门槛在 A、B、C 三条下分别是 0.20%、0.60%、1.50%。达不到 Tier1 时按 VIP 标准 maker 费。新入选者前 4 周享 Tier2（-0.3bp），并免周考核。USDC-M 返佣在 2025-09-11 从 -0.004/-0.006/-0.007/-0.008% 下调到当前值。另有一个“指定合约 -0.005%”促销（2025-06-17 公告，“till further notice”），见单独条目。已结束的促销：BTCUSDT 每档额外 +0.05bp（0.0005%），2026-02-08 23:59 UTC 结束；新上线 USDT 永续前 10 天 LP -0.006%，2026-01-16 结束。
- **taker 费**：所有档位都按 VIP 标准 taker 费，LP 计划不给 taker 优惠。另有独立的 Taker Program，见单独条目。
- **申请方式**：把成交量证明发到 mmprogram@binance.com，或联系 sales / key account 团队。也可以用 VIP Portal Liquidity Hub 的 Enroll 表单：可以选“Use my Binance volume”，也可以上传外部成交记录；需要登录、KYC 和 2FA。核查时没有提交任何表单。
- **官方条款的地区与验证要求**：适用 Binance.com 条款与受禁国家清单（2026-01-05 版）：美国（含美国公民和在美经营者）、加拿大、荷兰、古巴、朝鲜、伊朗、克里米亚、所谓 DPR/LPR 不得使用。美国居民和美国公民都不能用。Terms of Use（2026-10-27 生效）第 25.5 条禁止用 VPN 等手段改 IP 规避地区限制。KYC 与 2FA 是申请前提（VIP Portal）。日本居民自 2023-12-01 起被停止服务（见 notes）。
- **来源日期**：LP 公告 2025-10-30 发布，2026-01-26 更新为“直到另行通知”；umMaker 页 2026-11-11 实时读取；USDC 返佣调整见 2025-09-02 公告；BTC 促销公告 2025-11-12 发布、2026-02-03 更新；新上线促销 2025-07-24 发布、2025-10-27 修订
- **可信度**：高：档位与门槛有官方公告原文，umMaker 实时页也一致。中：持续义务里有没有报价质量审核，以及 2026-01-26 之后有没有定向调整。
- **来源**：<https://www.binance.com/en/support/announcement/detail/cde392fe431a4045a951d40d7498abbc>；<https://www.binance.com/en/fee/umMaker>；<https://www.binance.com/en/support/announcement/detail/3fb551d5630f446483c4aa1346513406>；<https://www.binance.com/en/support/announcement/detail/dfbc1ca68e58419bb5f47503d156d50b>；<https://www.binance.com/en/support/announcement/detail/06f67008a3ea4caebecc0cb266c26401>；<https://www.binance.com/en/vip-portal/liquidity-hub>

### LP 指定合约 -0.005% 返佣促销（2025-06-24 起，till further notice）

- **产品**：已合格 LP 在指定 USDⓈ-M 合约上的 maker 返佣：XRPUSDT、DOGEUSDT、ETHUSDT、1000PEPEUSDT、FARTCOINUSDT、SOLUSDT，以及 XRP/DOGE/ETH/1000PEPE/SOL 的 USDC 合约
- **准入门槛**：必须先是合格的 LP（门槛同 LP 计划）
- **持续义务**：同 LP 计划
- **maker 费 / 返佣**：USDT 交易对：所有合格 LP 不分档一律 -0.005%（-0.5bp）。USDC 交易对：公告在 2026-08-04 修订过，顶部注明 USDC 费率已更新，并指向 umMaker 页。但 umMaker 页没有列出指定合约的数字，CMS 正文里的表格仍写 -0.005%。USDC 指定合约现值不明。
- **taker 费**：VIP 标准 taker 费
- **申请方式**：不需要单独申请，LP 资格合格后自动适用
- **官方条款的地区与验证要求**：同 LP 计划
- **来源日期**：2025-06-17 发布；2025-08-22 修订；2026-08-04 修订 USDC 交易对
- **可信度**：中：USDT 部分有原文；USDC 指定合约的现值不明。
- **来源**：<https://www.binance.com/en/support/announcement/detail/a0268fbc13fd487a9ec9744a1a42480c>；<https://www.binance.com/en/fee/umMaker>

### USDC-M 永续限时手续费折扣（maker 0%）

- **产品**：所有 USDC 本位永续
- **准入门槛**：无门槛，所有合格用户自动适用
- **持续义务**：无
- **maker 费 / 返佣**：Regular 到 VIP9 的 maker 费都是 0.0000%。
- **taker 费**：Regular 0.0400%（用 BNB 抵扣 0.0360%）；VIP1 0.0320%；VIP2 0.0280%；VIP3 0.0256%；VIP4 0.0165%；VIP5 0.0149%；VIP6 0.0138%；VIP7 0.0121%；VIP8 0.0110%；VIP9 0.0094%。Taker Program 的折扣叠加在这个促销价上：公告原文写最高 18%；2026-11-10 至 2027-01-03 促销期内最高 20%。
- **申请方式**：自动生效
- **官方条款的地区与验证要求**：同 Binance.com 通用条款；公告写明 "may not be available in your region"
- **来源日期**：2025-12-09 发布，促销期从 2025-12-10 08:00 UTC 开始；2026-02-05 延到 03-04，2026-03-02 延到 04-01，2026-03-30 改为“直到另行通知”。2026-01 到 2026-11 的公告目录里没有终止公告。上一期（2025-09-11 至 12-10）maker 同样 0%，Regular taker 0.0275%。
- **可信度**：高（官方公告原文）。实时费率页 /en/fee/futureFee 在调研环境中显示 "No records found"，没能交叉核对当前生效值。
- **来源**：<https://www.binance.com/en/support/announcement/detail/03180947641b414ebcb9a6c407fe80e2>；<https://www.binance.com/en/support/announcement/detail/3fb551d5630f446483c4aa1346513406>

### USDⓈ-M 合约标准 VIP 费率（USDT-M）

- **产品**：USDT 本位合约（USDC-M 适用上面的促销）
- **准入门槛**：无。VIP 等级按 30 日合约成交量或 BNB 持仓确定，具体门槛未核实。
- **持续义务**：无
- **maker 费 / 返佣**：公开接口 /bapi/composite/v1/public/commission/futures-trade-level/get（futureFee 页的数据源，2026-11-11 读取）返回的 maker 费：VIP0 0.020%（2.0bp），VIP1 0.018%，VIP2 0.016%，VIP3 0.012%，VIP4 0.010%，VIP5 0.008%，VIP6 0.006%，VIP7 0.004%，VIP8 0.002%，VIP9 0%。支持文章（2026-05-01 更新）只确认了 Regular 档 0.02%。所有 VIP 档都没有负 maker 费，VIP 费率不是返佣。
- **taker 费**：同一接口：VIP0 0.050%，VIP1 0.050%，VIP2 0.040%，VIP3 0.032%，VIP4 0.030%，VIP5 0.027%，VIP6 0.025%，VIP7 0.022%，VIP8 0.020%，VIP9 0.017%。
- **申请方式**：无需申请
- **官方条款的地区与验证要求**：同通用条款
- **来源日期**：接口无日期，2026-11-11 读取；支持文章 2019-09-09 发布，2026-05-01 更新
- **可信度**：Regular 档高。VIP1 到 VIP9 中：数字来自未渲染的官方接口，没有页面能交叉核对；接口里的成交量门槛字段名是旧的 btcBusdFloor，所以门槛没有采用。
- **来源**：<https://www.binance.com/bapi/composite/v1/public/commission/futures-trade-level/get>；<https://www.binance.com/en/fee/futureFee>；<https://www.binance.com/en/support/faq/detail/360033544231>

### USDⓈ-M Futures Taker Program（含 2026-11-10 限时促销）

- **产品**：USDT-M 与 USDC-M 永续和交割合约（也适用 TradFi Perps）
- **准入门槛**：30 日 Binance 合约成交量 ≥ 1 亿 USDT 等值后可以提交申请表
- **持续义务**：每周考核，连续 3 周不达标会被移出，3 个月后才能重新申请
- **maker 费 / 返佣**：不涉及 maker（只给 taker 折扣）
- **taker 费**：按周 taker 成交占比分档（BTC/ETH/BNB 交易对或其余交易对，任一满足即可）：0.05%–0.2% 折扣 10%；0.2%–1% 折扣 14%；≥1% 折扣 18%（2025-08-12 版）。“折扣 10%”指按原价的 90% 收，不是中文的“打一折”。限时促销 2026-11-10 06:00 至 2027-01-03 23:59 UTC 期间，Tier2 提到 15%，Tier3 提到 20%，Tier1 仍是 10%，门槛不变。折扣叠加在 BNB 抵扣和 VIP 费率之上。
- **申请方式**：提交申请表，或发邮件到 futures-business@binance.com，或联系 sales / KA
- **官方条款的地区与验证要求**：同通用条款
- **来源日期**：原公告 2025-07-31 发布（2025-08-12 生效），2026-02-03、2026-02-04 修订；促销公告 2026-11-10
- **可信度**：高（官方公告原文）
- **来源**：<https://www.binance.com/en/support/announcement/detail/bec831262e4b4a49b021e6f4030921be>；<https://www.binance.com/en/support/announcement/detail/62c8e6f2b4d748ffa8bdb536b798d516>

### Futures VIP Starter Pack（新合约交易者起步包）

- **产品**：USDⓈ-M 合约
- **准入门槛**：三条要同时满足：账户注册 ≤180 天；API 交易占比 >50%；30 日合约量在 1,000 万到 5,000 万美元之间，或合约量 <1,000 万且现货量 >100 万美元。不满足的可以发邮件到 futures-business@binance.com 附材料申请，团队可能给出定制的阶段目标。
- **持续义务**：每个阶段都要达到量目标，否则被移出；第一次参加没达标的话，6 个月内不能再参加
- **maker 费 / 返佣**：阶段1（第 0–3 周，审核通过即可）：USDⓈ-M maker 0%，5 个 IP 白名单。阶段2（第 0–3 周月量 ≥5,000 万美元）：USDT-M -0.001%（-0.1bp），USDC-M -0.004%（-0.4bp），另给每分钟 5,000 笔下单或 5,000 条消息的限额。阶段3（第 4–7 周月量 ≥1 亿美元）：进入 4 周 LP 试用，USDT-M -0.003%，USDC-M -0.006%，50 个低延迟 IP 白名单。USDC 数字是 2025-07 公告原值，公告之后没有修订；同期 LP 的 USDC 返佣已在 2025-09 下调，所以起步包的 USDC 数字现在是否有效未知。
- **taker 费**：公告没写，应为 VIP 标准 taker 费
- **申请方式**：公告内的申请表，或联系 sales / KA，或发邮件到 futures-business@binance.com
- **官方条款的地区与验证要求**：同通用条款
- **来源日期**：2025-07-24 发布；没有修订记录，也没有找到终止公告
- **可信度**：中低：2026-11 是否仍在运行未确认。
- **来源**：<https://www.binance.com/en/support/announcement/detail/2266217dabcc43faa238dceb169d8536>

### Binance Futures Market Maker Program（FAQ）

- **产品**：USDⓈ-M 与 COIN-M 合约
- **准入门槛**：30 日成交量超过 1,000 BTC（现货）或 3,000 BTC（合约），并且要有“优质做市策略”。在其它交易所有相近成交量的也可以考虑。
- **持续义务**：按周评估 maker 成交量、买卖价差、挂单总量、挂单时长、做市时间。这是唯一提到报价质量指标的官方页面。
- **maker 费 / 返佣**：只写了“对选定做市交易对给出高于常规结构的 maker 返佣”，没有具体数字
- **taker 费**：未说明
- **申请方式**：把成交量证明发到 mmprogram@binance.com，或联系 Key Account Manager
- **官方条款的地区与验证要求**：未说明
- **来源日期**：2020-08-17 发布，2026-01-02 更新
- **可信度**：中低：和 LP 计划共用申请邮箱，可能是同一计划的旧说明；但页面 2026-01 还在更新，评估维度不能忽略。
- **来源**：<https://www.binance.com/en/support/faq/detail/b65fefd0fee84893ad946dc6f707dedc>

**未能确认**

- USDⓈ-M 各 VIP 等级的 30 日成交量和 BNB 门槛：接口字段名是旧的，没有页面能交叉核对；VIP1 到 VIP9 的费率数字也只有接口一个来源。
- 2025-06-17 指定合约促销在 2026-08-04 修订后，USDC 指定合约的返佣现值：公告指向 umMaker，但 umMaker 没有列出。
- 2025-12-09 公告提到 2025-12-10 有“updated USDC Liquidity Provider fee rates”，但没给新数字；umMaker 当前显示 USDC-M 与 USDT-M 相同（-0.001% 到 -0.005%），中间是否调整过、何时调整的不明。
- 全站 USDⓈ-M 每周 maker 总量，即 0.10% 和 0.05% 门槛对应的绝对美元额：官方没有公布。
- LP 实际审核会不会看报价质量（价差、深度、在线时长）：现行公告没写，旧 MM FAQ 写了。
- Futures VIP Starter Pack 在 2026-11 是否仍在运行，USDC-M 阶段返佣是否已经下调。
- LP 计划对个人和机构的文件要求、是否接受新注册账户直接申请：只确认了要完成 KYC 和 2FA。
- 来自日本 IP（AWS 东京）的 API 访问会不会受限，以及非日本居民在日本部署服务器的合规口径：官方没有明示。
- USDC-M maker 0% 促销何时结束：目前是“直到另行通知”，没有截止日。

## 二、币安现货与 Binance.US


### Binance Spot Liquidity Provider Program（现货流动性提供者计划；VIP Portal 中叫 Spot Maker Program；当前叠加 bStocks 限时规则）

- **产品**：Binance.com 现货和杠杆交易对（2024-08-26 公告原文：只覆盖 Binance.com 上列出的 spot and margin pairs），USDT、USDC 等计价币都适用，规则不按计价币区分。VIP Portal 写明法币交易对有额外权重，部分 BTC 交易对的成交不计入 maker 量。
- **准入门槛**：按每周 maker 成交量考核，不看资金量，也不设 maker 占比门槛。Tier1：周 maker 量占全站 0.05%，或周 maker 量 ≥ 25,000,000 USD；Tier2：0.15%；Tier3：0.50%；Tier4：1.00%（2024-09-09 起由 2.0% 下调）。bStocks 限时规则：2026-10-19 00:00 至 2026-11-15 23:59 UTC，按 bStocks 周 maker 量占比定档，四档分别为 0.05%/0.10%/0.50%/1.00%，得到的档位返佣适用于参与者交易的所有标的。这项规则 4 天后到期。达到 Tier1 自动纳入。未达 Tier1、但在 Binance 现货有超过 20,000,000 USD 成交量的用户，可申请 4 周试用，试用期享 Tier1 费率（0 maker）。其它交易所成交量：公告只写 with proof；但官方 VIP Portal Liquidity Hub 的报名流程提供 Use my Binance volume 和上传站外交易记录两个选项，说明报名时可以提交站外成交量。站外成交量能否满足 Binance 现货 2,000 万美元的试用条件，没有写明。
- **持续义务**：连续 3 周不满足任何一档就移出计划。禁止篡改程序代码、刷量和市场操纵。公开公告和 VIP Portal 都没有写在线时间、价差、深度义务。
- **maker 费 / 返佣**：Tier1 0.0000%；Tier2 -0.0040%（-0.4bp）；Tier3 -0.0060%（-0.6bp）；Tier4 -0.0080%（-0.8bp）。换算核对无误（0.0040% = 0.4bp）。最高档也只有 -0.8bp，达不到打平所需的 1–2.4bp。
- **taker 费**：公告原文是 Standard taker fees as per user's VIP level（2024 版只在 Tier1 一行写明）。按官方费率页：普通现货 taker Regular 0.100%，VIP9 0.023%；USDC 交易对 taker Regular 0.095%（BNB 抵扣后 0.07125%），VIP3 0.055%，VIP9 0.018%。
- **申请方式**：达标自动纳入。试用申请：发邮件到 mmprogram@binance.com 并附证明，或联系 Key Account Coverage / 销售代表。VIP Portal Liquidity Hub 另有 Enroll Now 表单。
- **官方条款的地区与验证要求**：仅限 Binance.com 账户。公告只写产品不一定在所有地区提供，没有列具体国家。bStocks 不向美国或美国人提供。Binance.com 禁止国家名单页（Updated 27 February 2024）在搜索摘要中第一项是 United States；本次 WebFetch 没能渲染出名单正文。资格看 KYC 居住地，不看服务器在哪，用东京 AWS 服务器不影响资格判定。
- **来源日期**：bStocks 规则公告 2026-10-15 发布，2026-10-19 生效，2026-11-15 到期；基础档位公告 2024-08-26 发布（2024-09-09 / 2024-09-17 生效）；VIP Portal 页面无日期。访问日期 2026-11-11。
- **可信度**：高：档位、返佣、试用条件、移出规则已逐项和 2026-10-15、2024-08-26 两份官方公告及 VIP Portal 对上。中：美国被禁，依据是官方页面的搜索摘要，正文没渲染出来。
- **来源**：<https://www.binance.com/en/support/announcement/74f92a17a4c84cf09c692a6010362c27>；<https://www.binance.com/en/support/announcement/6311b67d26804bf48c5d62f5beb91202>；<https://www.binance.com/en/vip-portal/liquidity-hub>；<https://www.binance.com/en/fee/trading>；<https://www.binance.com/en/legal/list-of-prohibited-countries/>

### Binance Altcoin LiquidityBoost Program（2025-06 首发；据第三方报道 2026-04 起扩容为 Spot Altcoin Liquidity Enhancement Program）

- **产品**：Binance.com 指定山寨币现货交易对：首发 18 个（官方新闻稿），据第三方报道 2026-04-06 起扩到约 40 个，另加 XAUT/USDT。具体对清单和是否含 USDC 对未核实。
- **准入门槛**：官方新闻稿（Binance 署名，经 PRNewswire 发布，2025-06-04）：Tier1 在指定对上 maker 量占比 0.5%，Tier2 1%。邀请 30 日成交量超过 20,000,000 USDT 等值的流动性提供者申请，成交量可以来自 Binance Spot and Margin or other platforms，也就是接受其它交易所的成交量。2026 版扩容后的门槛只有第三方来源。
- **持续义务**：未从官方原文核实。第三方报道称每周考核，连续 3 周不达标移出。
- **maker 费 / 返佣**：官方新闻稿：Tier1 返佣 0.5bp（-0.005%），Tier2 返佣 1bp（-0.010%）。同时符合 SLP 和本计划的账户只取较优费率（PANews 引述，第三方）。
- **taker 费**：未核实（官方新闻稿没写）
- **申请方式**：官方新闻稿：发邮件到 mmprogram@binance.com 并附成交量记录，或联系 Binance VIP key account coverage 团队。
- **官方条款的地区与验证要求**：同 Binance.com，美国居民不可用。
- **来源日期**：官方新闻稿 2025-06-04（2025-06-09 开始资格考核，2025-06-17 开始返佣）；2026-04-06 扩容只有第三方报道。2026-11 是否仍有效未核实。
- **可信度**：中：2025 版条款来自 Binance 署名的新闻稿（转载页，binance.com 原公告没找到）。低：2026 扩容版只有第三方来源，VIP Portal Liquidity Hub 也没列出这项计划，当前是否有效存疑。
- **来源**：<https://aapnews.aap.com.au/news/cision20250604AE02912>；<https://www.theblock.co/post/356887/binance-altcoin-spot-liquidity-program>；<https://cryptorank.io/news/feed/6984e-will-binance-boost-altcoins-new-liquidity>；<https://x.com/WuBlockchain/status/2041015720289718360>

### Binance USDⓈ-M Futures Maker Program（合约做市商计划；不属于现货，列出作对照）

- **产品**：Binance.com USDⓈ-M 合约，100 个以上
- **准入门槛**：按周成交量占比，或按报价排名考核，报名需提交表单。Tier1：0.20%（或不含 BTC/ETH 0.20%，或报价排名前 25–40%）；Tier2：0.60%（或排名前 10–25%）；Tier3：1.50%（或排名前 10%）
- **持续义务**：页面未写
- **maker 费 / 返佣**：Tier1 -0.003%（-0.3bp）；Tier2 -0.004%（-0.4bp）；Tier3 -0.005%（-0.5bp）
- **taker 费**：VIP 标准 taker
- **申请方式**：VIP Portal 表单，可上传站外交易记录
- **官方条款的地区与验证要求**：同 Binance.com 合约，美国居民不可用。合约另有地区限制，本次未核实。
- **来源日期**：页面无日期，访问于 2026-11-11
- **可信度**：中：来自官方页面，但没有日期，USDT 和 USDC 合约是否分开计算未核实
- **来源**：<https://www.binance.com/en/vip-portal/liquidity-hub>

### Binance.com 现货标准 VIP 费率（不是做市计划，列出作基准）

- **产品**：Binance.com 现货
- **准入门槛**：30 日成交量和 BNB 持仓两项都要满足。Regular：<1M USD；VIP1：≥1M 且 ≥5 BNB；VIP3：≥20M 且 ≥100 BNB；VIP9：≥4B 且 ≥5,500 BNB（VIP2 ≥5M 且 ≥25 BNB 来自原结果，本次没有复核）
- **持续义务**：无
- **maker 费 / 返佣**：Regular maker 0.100%（BNB 抵扣后 0.075%），VIP1 0.090%，VIP3 0.040%，VIP9 0.011%（BNB 抵扣后 0.00825%）。没有负费率。USDC 交易对的 maker 栏写作 Standard，页面没有给出单独数字（推断等于该档标准 maker 费，未经官方确认）。
- **taker 费**：Regular 0.100%；USDC 交易对 0.095%；VIP3 0.060%（USDC 交易对 0.055%）；VIP9 0.023%（USDC 交易对 0.018%）
- **申请方式**：自动
- **官方条款的地区与验证要求**：同 Binance.com
- **来源日期**：费率页无日期，访问于 2026-11-11
- **可信度**：高（数字直接来自官方费率页）
- **来源**：<https://www.binance.com/en/fee/trading>

### Binance.com 当前零费促销

- **产品**：Binance.com 现货指定交易对
- **准入门槛**：2026-11-11 在官方公告列表里没找到任何 USDC 现货零 maker 促销。正在进行的有两项。一是 RWUSD/USDT 现货和杠杆交易对零 maker 和零 taker，2026-10-13 08:00 UTC 开始，until further notice；这些对的成交不计入 VIP 等级，也不计入流动性提供者计划。二是 2026-10-28 公告的 bStocks 零 maker，覆盖 APPB/USDT、BSPB/USDT、GEVB/USDT、SKDDB/USDT、SKUUB/USDT，延长到 2026-11-30 23:59 UTC；原结果写成「全部 bStocks 交易对」，该公告并不支持。KGST/USDT 零费活动细节未取到。历史上的 USDC 零费活动（2025-08-12 至 2025-10-11，只给 VIP2–9 和 SLP 参与者）来自原结果引用的官方 X 帖，本次没有复核，而且已经结束。
- **持续义务**：无
- **maker 费 / 返佣**：上述指定对 0%，不是负费率
- **taker 费**：RWUSD/USDT 为 0；bStocks 公告没写 taker
- **申请方式**：自动
- **官方条款的地区与验证要求**：bStocks 不对美国人提供，只在 ADGM 招股框架下面向许可司法辖区的合格用户。RWUSD 需完成身份认证，按国家或地区限制。
- **来源日期**：2026-10-13、2026-10-28 公告；访问于 2026-11-11
- **可信度**：中：只查了最新 50 条公告，没找到 USDC 零费不等于确定没有
- **来源**：<https://www.binance.com/en/support/announcement/1dfe10f0e0fb4e7ab0eb8874e9fdab0e>；<https://www.binance.com/en/support/announcement/5a326408b6404d69b474f3fab7acfa66>；<https://www.binance.com/bapi/composite/v1/public/cms/article/list/query?type=1&catalogId=48&pageNo=1&pageSize=50>；<https://x.com/binance/status/1955189164577566728>

### Binance.US 现货标准费率（2026-04-22 起全员 0 maker）

- **产品**：Binance.US 现货。Binance.US 没有衍生品、合约或杠杆（原结果说法，本次没有复核）
- **准入门槛**：无门槛，所有用户适用
- **持续义务**：无
- **maker 费 / 返佣**：VIP1–9 全部 maker 0.0000%，没有负返佣
- **taker 费**：费率页正文：基础 taker 为 BNB/USD（Tier 0，目前唯一一对）0.01%，其它交易对 0.02%，30 日成交量 ≥$500M 时降到 0.01%。费率表数字：Tier I 对 VIP1–8 0.0190%，VIP9 0.0095%；Tier 0 0.0095%。表中数字正好是正文的 95%，看起来已经算进 BNB 支付的 5% 折扣（这是推断，页面没明说）。原结果写「再打 95 折」，可能重复计算了折扣。
- **申请方式**：自动
- **官方条款的地区与验证要求**：只限美国居民，且所在州获支持。不支持：AK、美属萨摩亚、CT、GA、关岛、ME、北马里亚纳、NY、NC、ND、OH、OR、TX、美属维尔京群岛、VT、WA。WI 部分支持：只能用加密资产，不能入金 USD。费率页另写 NY、NC 的 App 用户由 BitGo 托管、清算、结算，费率不同，与州名单把 NY、NC 列为不支持互相矛盾。
- **来源日期**：费率页无日期；州名单页显示 Updated over a week ago；0 maker 起始日 2026-04-22 来自原结果引用的官方博客和 BusinessWire 稿，本次没有复核；访问于 2026-11-11
- **可信度**：高：0 maker 和州名单已复核。中：taker 是否已含 BNB 折扣。
- **来源**：<https://www.binance.us/fees>；<https://blog.binance.us/zero-fee-trading/>；<https://www.businesswire.com/news/home/20260422787826/en/Binance.US-Slashes-Spot-Trading-Fees-to-Near-Zero-for-All-Users>；<https://support.binance.us/en/articles/9842798-list-of-supported-and-unsupported-states-and-regions>

### Binance.US Market Maker Program

- **产品**：Binance.US 现货指定对：BTC/USDT、ETH/USDT、SOL/USDT、XRP/USDT、ADA/USDT、DOGE/USDT、SUI/USDT、USD/USDT、HYPE/USDT（都是 USDT 对，没有 USDC 对，官方写会陆续增加）
- **准入门槛**：没有硬门槛。官方鼓励月总成交量超过 1,000 万美元的客户申请。没有硬性最低 maker 量。按 maker 量、价差、深度、交易对权重打分，检查是否双边挂单，挂单 ≥3 秒的权重更高。
- **持续义务**：宽限期后要满足 Liquidity and Depth Expectations 才能拿返佣，页面没有定义具体数值。Binance.US 可随时修改或取消计划。
- **maker 费 / 返佣**：合格参与者在指定对上 0 maker。排名第 1 最多再获 0.005%（0.5bp）返佣，第 2–5 名 0.002%（0.2bp）。前 2 周为宽限期：0 maker，不排名，无返佣。排名前 75% 的参与者在所有交易对 0 maker（现在全站已经 0 maker，这一项实际意义不大）。原结果写「按日发放」，本次核对的页面没看到这个说法，已删除。
- **taker 费**：按 VIP 等级（见 Binance.US 费率页）
- **申请方式**：填文章里链接的申请表，每周四 17:00 PDT / 20:00 EDT 滚动纳入；问题发邮件到 mmprogram@binance.us
- **官方条款的地区与验证要求**：同 Binance.US：美国居民，且所在州获支持
- **来源日期**：支持文章日期 2026-06-03，访问于 2026-11-11
- **可信度**：高（数字来自官方支持文章）
- **来源**：<https://support.binance.us/en/articles/9842933-what-is-the-binance-us-market-maker-program>

**未能确认**

- Binance.com 禁止国家完整名单：页面正文没渲染出来，只有搜索摘要显示第一项是 United States（页面标注 Updated 27 February 2024）。加拿大、荷兰等只有第三方来源。日本居民能否用 Binance.com（还是必须用 Binance Japan）未核实。
- SLP 试用条件里的 2,000 万美元 Binance 现货成交量，能否用站外成交记录代替。
- SLP、山寨币计划、合约 maker 计划是否有在线时间、价差、深度义务：公开页面没写，可能在协议里。
- 山寨币流动性计划 2026 版的官方原文、当前交易对清单、是否含 USDC 对、2026-11 是否仍有效。
- Binance.com 现货 USDC 交易对 maker 栏 Standard 的确切含义。
- Binance.com USDⓈ-M 合约 USDT 和 USDC 合约的标准费率和零费促销；合约 maker 计划是否分开计算 USDC 合约。
- KGST/USDT 零费活动的细节和截止日期。
- 2025-08 USDC 交易对零费活动的条款：只来自 X 帖，本次没有复核。
- Binance.US：费率页说 NY、NC 用户由 BitGo 服务，州名单页却把 NY、NC 列为不支持，两处矛盾，未解决；taker 表格数字是否已含 BNB 折扣。
- Binance.US MM 计划里 Liquidity and Depth Expectations 的具体数值。
- VIP2 门槛（≥5M 且 ≥25 BNB）本次没有复核。

## 三、OKX / Bybit / Bitget / Gate / Deribit


### OKX Global Liquidity Program（GLP）Maker，永续 Program B（申请制）

- **产品**：永续（Perpetuals），按 Type B 交易对考核。文件未区分 USDT 本位和 USDC 本位。
- **准入门槛**：按周考核，三项须同时满足：AUM、Organic VIP 等级、周 Maker 市占率（调整后）。Tier4：AUM≥10万美元，Organic VIP2，市占≥0.02%。Tier3：≥20万，VIP3，≥0.15%。Tier2：≥40万，VIP4，≥0.30%。Tier1：≥100万，VIP5，≥0.50%。永续的 TradFi 和 X-Perp 交易对，参与者分子按 ×2 计入；平台分母按 ×1 计，并扣除 Program A Tier1 机构的量。OKX API 文档另列做市商计划前提，满足其一即可：费率表 VIP2 及以上，或“其它交易所的合格做市商”。2026-04-08 起的期货 VIP 表中，VIP2 一行为资产≥20万美元、30 日期货成交≥1000万美元（本次未核实两者是“或”还是“且”）。
- **持续义务**：每周须同时满足 Organic VIP 等级和 Maker 市占率。考核周为周一至周日（UTC+8）；Program B 自动升降级，升级周二生效，降级周三生效。被取消资格后有 1 个月冷静期才能重新申请。每天把 maker 量和市占率发到账户邮箱。公开文件没有在线时长、价差、深度类报价义务；API 文档说义务和费率只告知通过申请者。API 文档还说明，做市商不能参加其它 VIP 类、成交量类促销或返佣。
- **maker 费 / 返佣**：计划不直接给费率，而是让你按某个 VIP 档的 maker 费结算：Tier4→VIP6，Tier3→VIP7，Tier2→VIP8，Tier1→VIP9+Colo。2026-04-08 生效的期货 maker 费（G1=Top10 交易对 / G2=其它交易对）：VIP6 为 0.0000% / 0.0000%；VIP7 为 −0.0020% / −0.0050%；VIP8 为 −0.0050% / −0.0100%；VIP9 为 −0.0050% / −0.0100%。换算成 bp：最高 G1 −0.5bp，G2 −1.0bp；入门档 Tier4 为 0bp。“+Colo”的额外优惠未公开。
- **taker 费**：按 Organic VIP 费率收取，GLP 只影响 maker 费。2026-04 期货表，格式为 G1 / G2：Regular 0.050%；VIP1 0.045%；VIP2 0.036%；VIP3 0.028%；VIP4 0.027%；VIP5 0.026%；VIP6 0.025%；VIP7 0.020% / 0.025%；VIP8 0.020% / 0.025%；VIP9 0.015% / 0.020%。
- **申请方式**：API 文档写的联系方式是 Institutional@okx.com。帮助中心“How do I register as a market maker?”提供表单或邮件渠道（本次未复核该页）。
- **官方条款的地区与验证要求**：OKX Risk & Compliance Disclosure（Last Updated 2026-07-08）列出的受限地区：阿富汗、加拿大、古巴、香港、伊朗、印度、日本、马来西亚、尼泊尔、朝鲜、叙利亚、克里米亚/顿涅茨克/卢甘斯克、乌兹别克斯坦，以及美国部分辖区和全部美国领地。美国居民须使用 OKX US；OKX US 是否提供永续，本次未确认。
- **来源日期**：GLP PDF 标注 2026-09-25；期货费率公告发布于 2026-03-24，2026-04-08 生效；合规披露 Last Updated 2026-07-08；API 文档于 2026-11-11 抓取
- **可信度**：中高。GLP 门槛已逐页渲染 PDF 核对；VIP 费率表来自 en-us 公告；API 文档的做市前提已核对。PDF 页脚写着“Confidential and Proprietary”，却放在公开 CDN 上，可能随时更新；未能读取 okx.com/fees 实时表。
- **来源**：<https://www.okx.com/cdn/assets/files/269/D729D0E004C090C3.pdf>；<https://www.okx.com/en-us/help/advance-notice-adjustment-to-vip-tier-and-future-fees>；<https://www.okx.com/docs-v5/en/>；<https://www.okx.com/help/sign-up-and-onboarding>；<https://www.okx.com/en-us/help/risk-compliance-disclosure>

### OKX Global Liquidity Program 永续 Program A

- **产品**：永续（Type A 战略交易对）
- **准入门槛**：仅限邀请。AUM≥500万美元，Organic VIP8，周 Maker 市占率（Type A 交易对）≥1.50%。
- **持续义务**：连续 3 个考核周不达标，可能被移出 Program A。
- **maker 费 / 返佣**：VIP9+Colo。VIP9 期货 maker 为 −0.0050%（G1）/ −0.0100%（G2），即 −0.5 / −1.0bp。
- **taker 费**：按 Organic VIP 费率
- **申请方式**：仅限邀请
- **官方条款的地区与验证要求**：同 OKX 主站
- **来源日期**：2026-09-25
- **可信度**：高（官方 PDF 已渲染核对）
- **来源**：<https://www.okx.com/cdn/assets/files/269/D729D0E004C090C3.pdf>

### Bybit Market Maker Incentive Program：Perpetual & Expiry

- **产品**：永续与交割，分三组：Group 1（BTCUSDT、ETHUSDT、SOLUSDT、XRPUSDT 等）；Altcoin（明确包含 USDC 合约，以及 High Growth、Mid-Tier、Long Tail、Innovation Zone、Pre-Market）；TradFi。
- **准入门槛**：按 30 日加权 Maker 市占率定档：MM1≥0.03%，MM2≥0.50%，MM3≥1.00%。权重：Group1 为 1x；Altcoin（不含 Innovation Zone 和 Pre-Listing）为 8x；Innovation Zone 和 Pre-Listing 为 1x；TradFi 为 20x。零费率交易对的成交量不计入。新加入者有 1 个月试用期。页面没写资产门槛，也没写是否接受其它交易所的成交证明。
- **持续义务**：每月评估，主账户与子账户合并计算，市占率向上取整到 4 位小数。挂单量至少为该合约最小下单量的 10 倍。当月不达标可能被取消资格。页面没有在线时长、价差、深度等量化义务。
- **maker 费 / 返佣**：顺序为 Group1 / Altcoin（含 USDC）/ TradFi。MM1：−0.0010% / −0.0020% / −0.0010%；MM2：−0.0025% / −0.0040% / −0.0025%；MM3：−0.0040% / −0.0060% / −0.0050%。即 −0.1 到 −0.6bp。
- **taker 费**：做市页只写“Based on Pro tier”。研究员给出的衍生品 Pro 档：Pro1≥1亿美元，taker 0.028%，maker 0.010%；……Pro6≥50亿，taker 0.015%，maker 0%；普通 VIP0 永续 maker 0.02%、taker 0.055%。这些出自 Trading-Fee-Structure 页，本次未复核。
- **申请方式**：新申请者发邮件到 institutional_services@bybit.com，标题写“Market Maker Application”；已有做市商联系客户经理。等级不会自动升级，须申请审核。
- **官方条款的地区与验证要求**：Service Restricted Countries 页（Last updated 2026-10-16）列出：美国、中国大陆、香港、新加坡、加拿大、朝鲜、古巴、伊朗、乌兹别克斯坦、克里米亚及乌克兰非政府控制区、苏丹、叙利亚。该列表没有日本。但据多家媒体报道，Bybit 于 2025-10 暂停日本新用户，2025-12-22 宣布停止服务日本居民，并从 2026 年起逐步限制账户；被判定为日本居民的用户须在 2026-01-22 前完成 KYC2。本次未找到 Bybit 官方原文。
- **来源日期**：做市计划页 Last updated 2026-10-21；限制国家页 Last updated 2026-10-16；日本退出报道日期为 2025-12-22
- **可信度**：高：做市费率、门槛和地区页已用 curl 抓官方 HTML 逐项核对。Pro 档 taker 未复核；日本部分只有第三方来源，可信度中等。
- **来源**：<https://www.bybit.com/en/help-center/article/Introduction-to-the-Market-Maker-Incentive-Program>；<https://www.bybit.com/en/help-center/article/Trading-Fee-Structure>；<https://www.bybit.com/en/help-center/article/Service-Restricted-Countries>；<https://cointelegraph.com/news/bybit-discontinue-services-japanese-residents-citing-regulations>

### Bitget Liquidity Incentive Program v2（期货做市商）

- **产品**：期货（页面以 USDT 本位为主，没有为 USDC 本位单列做市条款）
- **准入门槛**：申请材料按目标档位提交，以下三种证明满足其一即可：(a) Bitget 账户资产（USDT）达标：Tier5≥5万，Tier4≥10万，Tier3≥50万，Tier2≥100万，Tier1≥200万；(b) 其它交易所的做市档位证明，截图或视频须显示日期和 UID；(c) Bitget 30 日 maker 量证明。所以 5 万资产不是硬性门槛，可以用其它交易所的做市档位证明代替。每两个月只能申请一次。之后按做市评分排名定档：前10%=T1，前30%=T2，前50%=T3，前70%=T4，前80%=T5，其余撤销。
- **持续义务**：每分钟随机快照 3 次（每天 4320 次）。合格快照须满足挂单时长、最小数量和价差三项条件。期货 A 组：价差 0.05% 时每边≥5000 USDT（权重 20），0.10% 时≥10000（权重 10）。B、C 组：0.05% / 1000（50）、0.10% / 2000（30）、0.30% / 3000（20）、0.50% / 5000（10）。期货群组权重（Table 1）：A=1、B=20、C=10。做市评分由日 maker 量、合格快照率和权重算出，按月累计。
- **maker 费 / 返佣**：期货 maker，按页面顺序为 Group A / B / C：T1 −0.005% / −0.010% / −0.005%；T2 −0.004% / −0.008% / −0.004%；T3 −0.002% / −0.004% / −0.002%；T4 −0.001% / −0.001% / −0.001%；T5 0.000%。即最高 −1.0bp（B 组），入门档 0 到 −0.1bp。撤销后按 PRO/VIP 档收费。
- **taker 费**：按 PRO/VIP 档收取，v2 页面未列具体数字。
- **申请方式**：通过 Bitget Institutional Team 申请：partner.bitget.com/bg/Institutional，或邮件 institutional@bitget.com，或 Telegram @Bitget_Institutional_Ops。只做期货的申请者须提交期货相关材料。
- **官方条款的地区与验证要求**：Terms of Use（页面写 2026-11-04 更新）的禁止国家包括：美国（含领地）、日本、加拿大、新加坡、香港、德国、法国、奥地利、马来西亚、泰国、阿联酋、俄罗斯、哈萨克斯坦等。第 8.6 条禁止用 VPN 改 IP 规避限制。日本：2026-08-03 起不接受新注册，2026-11-01 起逐步限制账户，2026-12-31 起强制平仓（官方公告发布于 2026-08-03）。
- **来源日期**：v2 页发布于 2026-06-30，同日 17:00（UTC+8）更新；ToU 更新于 2026-11-04；日本公告发布于 2026-08-03
- **可信度**：中高：数字已复核。期货费率表在抓取时被展平，A/B/C 列的对应关系是按顺序推定的，但与 Table 1 的群组顺序一致。
- **来源**：<https://www.bitget.com/support/articles/12560603813134-liquidity-incentive-program-v2>；<https://www.bitget.com/support/articles/360014944032-terms-of-use>；<https://www.bitget.com/support/articles/12560603890270>

### Gate Global Market Maker Program（期货）

- **产品**：USDT 本位永续（负 maker 费只适用于 USDT 永续）
- **准入门槛**：过去 30 日在 Gate 或其它交易所的期货成交≥5000万美元即可申请，明确承认其它交易所的成交量。月度期货 maker 量≥平台总量 0.15% 的，享负 maker 费。在其它交易所做市的用户可凭近 30 日成交量申请 60 天 MM+1 和 VIP+1 试用（现行程序页仍写有）。
- **持续义务**：月度 maker 占比及报价评估；具体规则在另附的 PDF 中。
- **maker 费 / 返佣**：现行各档返佣数字没有公开，条款和交易对清单在另附的 PDF 中。2022-12 的历史公告写过 −0.015%（−1.5bp），已不能当作现值。
- **taker 费**：页面只写“competitive”，没有数字。
- **申请方式**：在程序页点“Apply for futures program”，或邮件 mm@gate.com，或联系 KAM（邮件和 KAM 渠道本次未复核）。
- **官方条款的地区与验证要求**：程序页注明不对英国及 User Agreement 定义的 Restricted Locations 开放。Restricted Locations 页（发布于 2024-11-22，较旧）列有美国、日本、中国大陆、新加坡、加拿大、英国、法国、德国、韩国、泰国、阿联酋等。
- **来源日期**：程序页无日期（2026-11-11 抓取）；限制地区页发布于 2024-11-22
- **可信度**：低到中：门槛已复核，现行返佣数字缺失。
- **来源**：<https://www.gate.com/global-market-maker-program>；<https://www.gate.com/institution/program>；<https://www.gate.com/announcements/article/29074>；<https://www.gate.com/help/guide/faq/40959/restricted-locations>

### Gate USD1 本位永续限时费率优惠（非做市计划）

- **产品**：9 个 USD1 本位永续：BTC、ETH、SOL、XAU、XAG、SPCX、SNDK、MU、SKHYNIX
- **准入门槛**：VIP0 至 VIP16 所有用户
- **持续义务**：无
- **maker 费 / 返佣**：maker 0%（零费，无返佣）
- **taker 费**：原费率的 25%（BTC/USD1 VIP0 原 taker 0.0375%，折后约 0.0094%）
- **申请方式**：自动适用
- **官方条款的地区与验证要求**：同 Gate 主站（美国、日本受限）
- **来源日期**：2026-08-13 06:00 UTC 起生效，截止日为“直至 Gate 另行通知”
- **可信度**：高（已复核；公告未写排除做市商）
- **来源**：<https://www.gate.com/announcements/article/101117>

### Deribit 自动费率档（没有公开的永续做市商返佣计划）

- **产品**：永续和期货（反向合约与 USDC 线性合约共用一张费率表）
- **准入门槛**：自动档。VIP1：USDC 权益≥10万美元或总权益≥25万美元。VIP2 至 VIP7 看 30 日期货成交或期权成交（二者满足其一）：VIP2≥1亿，VIP3≥5亿，VIP4≥10亿，VIP5≥15亿，VIP6≥30亿，VIP7≥150亿。
- **持续义务**：没有报价义务。升降级规则（每天 12:00 UTC 升级、每月降级）沿用研究员的结论，本次未复核。
- **maker 费 / 返佣**：永续和期货 maker（bp）：Standard 1.5；VIP1、VIP2、VIP3 均为 0；VIP4 −0.2；VIP5 −0.3；VIP6 −0.4；VIP7 −0.4。
- **taker 费**：永续和期货 taker（bp）：Standard 3.5；VIP1 3；VIP2 2.5；VIP3 2；VIP4 1.75；VIP5 1.5；VIP6 和 VIP7 均为 1.4。
- **申请方式**：自动适用。知识库里没有公开的永续做市商返佣计划。
- **官方条款的地区与验证要求**：Restricted Jurisdictions（研究员称更新于 2026-10-06，本次未复核）：美国、日本、加拿大等。机构可经 Coinbase Bermuda（CBBM）作为经纪商交易，费率与本页相同。
- **来源日期**：费率页 updated_at 为 2026-11-11T09:46:20Z
- **可信度**：高：费率表已通过官方 Zendesk JSON API 复核；网页本身返回 403。
- **来源**：<https://support.deribit.com/hc/en-us/articles/25944746248989-Fees>；<https://support.deribit.com/hc/en-us/articles/25944487427741-Restricted-Jurisdictions>；<https://insights.deribit.com/exchange-updates/new-fee-tier-on-perpetuals-and-futures/>

**未能确认**

- OKX VIP 档的资产和成交门槛是“或”还是“且”；okx.com/fees 实时表；VIP9+Colo 的额外优惠；GLP 的报价义务（只告知通过申请者）
- OKX 和 Bybit 平台总 maker 量，因此无法把 0.02% 或 0.03% 的市占门槛换算成美元
- Bybit 是否接受其它交易所的成交证明、有无资产门槛；Bybit 日本退出的官方原文；衍生品 Pro 档 taker 数值（本次未复核）
- Bitget v2 期货费率表 A/B/C 列标签的原始对应关系（抓取时被展平）；PRO 档 taker 数值
- Gate 现行期货 MM 各档的返佣和 taker 数值（在未公开的 PDF 中）
- Deribit 是否有不公开的永续做市协议；限制地区页的最新日期（本次未复核）
- 各交易所是否对日本 IP（如 AWS 东京）的 API 访问实行地理封锁
- OKX US 是否向美国居民提供永续

## 四、Kraken


### Kraken Futures 标准费率表（国际，crypto/FX 永续 PF_*，Tier 1–17）

- **产品**：PF_* 永续，全部以 USD 计价，多币种保证金；不区分 USDT/USDC 合约
- **准入门槛**：按 30 日期货量、30 日现货量或平台资产 AoP 三者中最高的一档定档，三者任达其一即可。期货量门槛：T1 $0+，T2 $5M，T3 $10M，T4 $15M，T5 $25M，T6 $40M，T7 $50M，T8 $75M，T9 $100M，T10 $150M，T11 $250M，T12 $300M，T13 $400M，T14 $500M，T15 $1B，T16 $2B，T17 >$5B。同档的现货量/AoP 门槛：T11 $5M/$5M，T12 $10M/$10M，T13 $50M/$20M，T14 $100M/$25M，T15 $250M/$50M，T16 $400M/$80M，T17 $500M/$100M。规则自 2026-07-09 生效。US/CA/NZ 账户的期货量不计入定档，只算现货量和 AoP。
- **持续义务**：无报价义务，只按 30 日滚动成交量或时点 AoP 定档。AoP 档位会随行情或提现即时变动。
- **maker 费 / 返佣**：Maker：T1 0.02%（2bp），T2 0.0175%，T3 0.015%，T4 0.0125%，T5 0.01%，T6 0.0075%，T7–T8 0.005%，T9–T10 0%，T11–T13 −0.003%（返 0.3bp），T14 −0.005%（返 0.5bp），T15–T17 −0.006%（返 0.6bp）。
- **taker 费**：T1 0.05%，T2 0.045%，T3 0.04%，T4 0.035%，T5 0.03%，T6 0.0275%，T7 0.025%，T8 0.0225%，T9 0.02%，T10 0.018%，T11 0.0175%，T12 0.017%，T13 0.016%，T14 0.015%，T15 0.0135%，T16 0.013%，T17 0.0125%
- **申请方式**：自动定档，无需申请
- **官方条款的地区与验证要求**：不对美国居民开放。instruments 接口（2026-11-11 实测）：209 个 PF_ 合约中 202 个 mtf=true，9 个 countriesBanned=[GB]。
- **来源日期**：gb/pro/fees 页面未标日期，2026-11-11 抓取；新费率档博客 2026-07-09；cross-platform 支持文章 2026-10-30 更新
- **可信度**：高（官方费率页，已逐档核对）
- **来源**：<https://www.kraken.com/gb/pro/fees>；<https://blog.kraken.com/product/pro/new-kraken-pro-fee-tiers>；<https://support.kraken.com/articles/cross-platform-fee-tier-changes>；<https://futures.kraken.com/derivatives/api/v3/instruments>

### RWA 永续 Tier 11–17 促销费率（2026-11-12 至 2027-02-10）

- **产品**：RWA 永续（股票、指数、商品、xStocks）。不覆盖 crypto/FX 永续，这两类按 Spot & Futures 表收费
- **准入门槛**：按 30 日期货量定档，T11 $250M+ 至 T17 >$5B
- **持续义务**：无
- **maker 费 / 返佣**：页面只列一套数字，与 crypto 期货表相同：T11–13 −0.003%，T14 −0.005%，T15–17 −0.006%。脚注只说 T11–17 的促销费率适用于 2026-11-12 至 2027-02-10，未给出非促销的标准值。
- **taker 费**：T11 0.0175% 至 T17 0.0125%
- **申请方式**：自动适用
- **官方条款的地区与验证要求**：xStocks 不对美国或美国人开放。最低一档要 $250M 月量。
- **来源日期**：页面未标日期，2026-11-11 抓取
- **可信度**：中（促销值与标准值的区别未写明）
- **来源**：<https://www.kraken.com/gb/pro/fees>

### Kraken Liquidity Provider Program（LP1–LP5，2026-09-01 上线）

- **产品**：现货、期货（PF_*）、xStocks；alts 和 US 衍生品份额也可作定档路径
- **准入门槛**：按滚动 30 日 Maker Contribution Share（占 Kraken 全站 maker 量的比例）定档，现货、期货、alts、US 衍生品任一路径达标即可，不设固定名义量门槛。各档份额阈值未公开：页面有一张「≥0.20%」卡片，但没说对应哪档；博客只以「sub-1% share threshold」举例。博客称新申请者可申请一周 LP3 试用，以试用期表现确定起始档。上线时有两个月宽限期，按当时总量和份额定初始档。现行页面未提及可凭其他交易所的成交证明申请。
- **持续义务**：维持滚动 30 日 maker 份额，档位变动次日 00:00 UTC 生效。每个日历年有两次非连续的豁免，须在评估期结束前申请，每次保留一个 30 日窗口。LP3 起可获信用额度，条款由机构团队双边商定。页面与博客均未列在线时间、价差、深度义务，以未公开的 Program Terms 为准。
- **maker 费 / 返佣**：LP1 maker 0 费，LP2 起有返佣。博客给出的顶档最高值：现货 −0.005%（0.5bp），期货 −0.006%（0.6bp），xStocks −0.020%（2bp）。页面写的「最高 0.020%」指 xStocks。LP5 图示 alt 文本为 −0.020%/0.040%，页面未标明哪个是 maker、哪个是 taker。LP2–LP4 的具体数字未公开。
- **taker 费**：未公开
- **申请方式**：在 LP 页面点「Unlock program guide」填表并描述交易方式，由客户经理回复你大概能进的档位；也可下载费率表。机构做市商可走 institutions/market-makers 页面（本次未重新核对）。
- **官方条款的地区与验证要求**：页面和博客均未写地区资格。xStocks 不对美国人开放。期货部分走国际/MTF，美国居民不可用。
- **来源日期**：博客 2026-09-04；LP 页面未标日期，2026-11-11 抓取
- **可信度**：中（档位阈值与中间档费率未公开）
- **来源**：<https://www.kraken.com/pro/liquidity-provider-program>；<https://blog.kraken.com/product/promotions/kraken-liquidity-provider-program>；<https://www.kraken.com/institutions/market-makers>

### Futures Incentive Rebate 费率表（新上市与指定长尾合约）

- **产品**：2026-02-24 那周起新上市的 crypto 永续（前 6 个月），以及 2026-04-01 起一批指定 PF_* 合约（PF_1INCHUSD…PF_ZRXUSD，至少 6 个月）。instruments 中 95 个 PF_ 合约挂在 feeScheduleUid 4845910e
- **准入门槛**：30 日期货量：$0 / $5M / $10M / $15M / $25M / $50M / $100M / $250M / $500M / $1B / $5B
- **持续义务**：无
- **maker 费 / 返佣**：0.02%、0.0175%、0.015%、0.0125%、0.01%、0.005%、0%（$100M）、−0.005%（$250M）、−0.007%（$500M）、−0.01%（$1B 与 $5B，返 1bp）
- **taker 费**：0.05%、0.045%、0.04%、0.035%、0.03%、0.025%、0.02%、0.0175%、0.015%、0.0135%、0.0125%
- **申请方式**：自动适用
- **官方条款的地区与验证要求**：所引为澳洲版文章：衍生品由 Beaufort Fiduciaries 提供，仅限批发客户。美国不可用。
- **来源日期**：支持文章 2026-10-30 更新
- **可信度**：中（具体合约是否在名单内需逐个查）
- **来源**：<https://support.kraken.com/au/articles/futures-maker-rebate-april-2026>；<https://futures.kraken.com/derivatives/api/v3/instruments>

### Futures 升一档 + 2x INK Points（VIP 限定）

- **产品**：Kraken Futures 永续与指数
- **准入门槛**：Kraken VIP 档客户（条款未定义 VIP），账户须完成全部验证且状态良好
- **持续义务**：无
- **maker 费 / 返佣**：在当前期货档基础上自动升一档，至 2026-11-14 23:59 UTC。INK 积分 2 倍至 2026-11-30 23:59 UTC。活动自 2026-10-14 开始。
- **taker 费**：同样升一档
- **申请方式**：自动适用，无需报名
- **官方条款的地区与验证要求**：排除英国、美国、加拿大、澳洲、瑞士、巴西、阿根廷
- **来源日期**：条款页未标日期，2026-11-11 抓取
- **可信度**：高
- **来源**：<https://www.kraken.com/legal/2x-ink-points-futures-boost-terms>

### Kraken Derivatives US 永续（Bitnomial 上市，CFTC 监管）

- **产品**：美国永续，USD 计价，仅 USD 保证金，无 USDT/USDC 合约
- **准入门槛**：在 Kraken Pro 账户中解锁 US futures
- **持续义务**：未见做市义务
- **maker 费 / 返佣**：按张计费，页面未提 maker/taker 区分：all-in 每张每边 $0.0113（佣金 $0.0003 + 交易所/清算 $0.001 + NFA $0.01）。未见 maker 返佣。
- **taker 费**：同上
- **申请方式**：在 Kraken Pro 内解锁
- **官方条款的地区与验证要求**：面向美国客户。州排除名单未查到。
- **来源日期**：US Futures Fees 文章 2026-10-30 更新
- **可信度**：中（合约面值未查到，无法换算成 bp）
- **来源**：<https://support.kraken.com/articles/us-futures-fees>；<https://support.kraken.com/articles/us-perpetual-futures>

### Kraken 现货费率与选定低流动性现货对 maker 返佣

- **产品**：Kraken Pro 现货
- **准入门槛**：标准表按 30 日现货量或 AoP 取较优者：T12 $10M/$10M，Pro1 $50M/$20M，Pro5 $500M/$100M。选定对按 30 日量，$10M+ 起有返佣。
- **持续义务**：无（LP 计划另计）
- **maker 费 / 返佣**：标准表：T1 0.40%，T2 0.30%，T3 0.22%，T4 0.20%，T5 0.15%，T6 0.12%，T7 0.10%，T8 0.08%，T9 0.06%，T10 0.04%，T11 0.02%，T12 至 Pro5 0%。选定对：$0 0.23% 递减，$5M 0%，$10M+ −0.02%（返 2bp）。
- **taker 费**：标准表 T1 0.80% 递减至 Pro5 0.05%。选定对：$0 0.40% 递减，$10M 0.10%，$100M+ 0.08%（0.08% 需同时使用 Futures/Custody/Staking 的机构客户）。
- **申请方式**：自动适用
- **官方条款的地区与验证要求**：现货对美国居民开放。选定对博客未写地区限制。
- **来源日期**：cross-platform 文章 2026-10-30 更新；选定对博客 2025-06-25，自 2025-06-27 起每月复核，2026-11 是否仍有效未确认
- **可信度**：中
- **来源**：<https://support.kraken.com/articles/cross-platform-fee-tier-changes>；<https://blog.kraken.com/product/promotions/maker-rebates-select-spot-pairs>

**未能确认**

- LP1–LP5 各档的 maker 份额阈值，LP2–LP4 的返佣数字和各档 taker（需填表获取 program guide，按规定未填）；LP5 图示 −0.020%/0.040% 的含义。
- LP Program Terms 中的在线时间、价差、深度义务，以及地区资格。
- RWA 永续 T11–17 的非促销标准费率。
- Kraken Derivatives US 永续合约面值（无法把 $0.0113/张换算成 bp）、是否有 maker/taker 区分或做市计划、各州排除名单。
- 选定现货对 −0.02% 返佣在 2026-11 是否仍有效，以及适用对清单。
- VIP 档的定义。
- rebateLevels 字段将来是否填值，以及与 LP 计划的对应关系。
- 能否凭其他交易所的成交证明申请 LP 或档位匹配：现行页面未提及。
- 2025 年 0% maker 促销与 EEA 期货免费促销的结束日期未经官方页面复核。

## 五、Coinbase


### CDE Perp Futures Market Maker Program（美国永续式期货做市计划，Submission #2026-52 修改版；前一版为 #2026-48，2026-09-01 生效）

- **产品**：CFTC 监管的美国永续式期货，共 25 个：BIP（nano BTC）、ETP（nano ETH）、SLP、XPP、BCP、LCP、DOP、AVP、LNP、POP、SHP、XLP、HEP、ADP、SUP、C50、PAU、ZEC、PEP、AVE、OND、ENA、NER、HYP、BNB
- **准入门槛**：申请制。参与者须同意按计划的报价要求做双边报价，并提交申请，经交易所批准后才算 Program Participant。交易所可视市场情况和参与人数拒绝新申请者，也可无限期列入 waitlist。初始期（2025-07-21 至 2026-01-31）向所有人开放，不设人数上下限；续期可对新人关闭。初始期内成交过至少 1 张 BIP 或 ETP 的参与者，续期时不用排队，还可获得后续加密期权做市计划的名额。公开文本没有成交量、资金或 maker 占比门槛，也没有提到可以用其它交易所的成交证明申请。
- **持续义务**：Quoting Requirements 一节已涂黑（[REDACTED]）。公开文本只写了：交易所监控表现，不达标可撤销资格；新参与者从入会当月 1 日或 15 日开始评估报价，取表现更好的一个。
- **maker 费 / 返佣**：激励部分在公开版中已涂黑，无法确认有没有返佣、返多少。
- **taker 费**：公开版未披露计划内费率。
- **申请方式**：向 Coinbase Derivatives 提交计划申请。公开文件没有申请链接，只有监管联系人邮箱和 coinbase.com/derivatives。2024-06 的 Exchange Liquidity Program PDF 里，CDE 相关咨询邮箱是 futures.sales@coinbase.com。
- **官方条款的地区与验证要求**：CDE 是美国 DCM，美国居民可通过 FCM（如 Coinbase Financial Markets）交易。计划文本没有写地区限制。
- **来源日期**：CFTC 提交日期 2026-09-16，2026-10-01 起生效；计划期限 2026-06-08 至 2026-11-30。截至 2026-11-11，没有在 CFTC 检索到续期申报。
- **可信度**：中：准入框架已用 CFTC 原文逐字核对，可信度高；激励数额和报价义务被涂黑，未知。
- **来源**：<https://www.cftc.gov/filings/orgrules/rules09162626786.pdf>；<https://www.cftc.gov/filings/orgrules/rules08172617318.pdf>

### CDE Anchor Partner Program（Submission #2026-43）

- **产品**：所有加密 nano 期货和永续期货，但不含 BTI、ETI、SLC、XRL；只限电子盘成交，block 不算
- **准入门槛**：只对 Professional Trader 开放，须申请，经 onboarding 团队审核批准。按定义，使用全自动下单系统的账户不算 Non-Professional，所以自动化团队会被归为 Professional，满足身份条件。其它要求已涂黑。
- **持续义务**：已涂黑；交易所会监控参与者表现。
- **maker 费 / 返佣**：Requirements and Incentives 一节已涂黑。
- **taker 费**：未披露
- **申请方式**：向 CDE onboarding 团队申请，公开文件没有链接。
- **官方条款的地区与验证要求**：美国 DCM，美国居民可经 FCM 参与；文件没有写地区限制。
- **来源日期**：CFTC 提交日期 2026-07-15，2026-08-01 生效；期限 2026-08-01 至 2027-07-30
- **可信度**：中：结构已对照原文核实；激励未知。
- **来源**：<https://www.cftc.gov/filings/orgrules/rules07152610341.pdf>

### CDE 交易所费率表（Fee Schedule，Submission #2026-46，2026-08-17 生效）

- **产品**：CDE 全部合约，包括 BIP、ETP 等永续式期货
- **准入门槛**：按账户类别收费：Market Maker（与 CDE 签了做市协议的账户）、Non-Professional（不得使用全自动下单系统等）、Professional（其余所有账户）。
- **持续义务**：无
- **maker 费 / 返佣**：按每张合约、买卖每边收费，不区分 maker 和 taker。BTI、ETI、SLC、XRL 四个大合约：Market Maker 电子盘 $0.45，Non-Pro 和 Pro 电子盘 $0.75，block $0.20。其余合约（BIP、ETP、BIT、ET、各类永续、商品、指数等）共用一行费率：Market Maker 电子盘 $0.07，Non-Pro 和 Pro 电子盘 $0.10，block 费从 $0.05 改为 $0.01。原文核对后确认这一行由所有小合约共用。没有 maker 返佣。换算：BIP 每边 $0.10 ÷（0.01 × BTC 价格）；BTC 按 10 万美元算约 1 bp，Market Maker 费率约 0.7 bp，实际以成交时价格为准。这只是交易所费，FCM 佣金另计，金额未查到。
- **taker 费**：与 maker 相同（按张收费，不分 maker 和 taker）
- **申请方式**：不用申请，经 FCM 开户就能交易；要拿 Market Maker 费率，须与 CDE 签做市协议。
- **官方条款的地区与验证要求**：美国居民可用，须通过 FCM 的 KYC 和衍生品账户审核。
- **来源日期**：CFTC 提交日期 2026-08-03，2026-08-17 起生效（取代 2026-06-17 版）
- **可信度**：高：已用 pdftotext 提取原文核对，费率由小合约共用一行。
- **来源**：<https://www.cftc.gov/filings/orgrules/rules08032613651.pdf>

### CDE 其它做市计划：Crypto MMP #2026-53、Equity Index Perp Style MMP #2026-56、Mag7+Crypto MMP #2026-58、Non-Crypto MMP #2026-54

- **产品**：Crypto MMP 覆盖 BTI、ETI、BIT、ET、BCH、LC、DOG 等到期期货；Equity Index Perp 覆盖 TEK、DEF 等指数永续；Mag7 MMP 覆盖 MC；Non-Crypto MMP 覆盖 NOL、GOL、SLR、NGS、CU、PT
- **准入门槛**：都是申请制，经审批，须做双边报价；Crypto MMP 和 Equity MMP 写明交易所可拒绝新申请或列入 waitlist。Non-Crypto MMP 写的是对任何完成申请并同意报价要求的 Participant 开放，但仍需审批；当月 15 日前开始报价的，当月入计划，否则从下月第一个工作日起算。
- **持续义务**：已涂黑
- **maker 费 / 返佣**：义务和激励部分全部涂黑
- **taker 费**：未披露
- **申请方式**：向 CDE 申请
- **官方条款的地区与验证要求**：美国 DCM，美国居民可经 FCM 参与
- **来源日期**：四份都在 2026-09-16 提交、2026-10-01 生效，期限都到 2026-11-30 结束。开始日期：Crypto MMP 和 Equity MMP 为 2026-06-08，Non-Crypto MMP 为 2026-05-01，Mag7 MMP 为 2025-09-22（原定 2026-09-30 结束，延到 2026-11-30）。
- **可信度**：中：框架已对照原文核实；激励未知。
- **来源**：<https://www.cftc.gov/filings/orgrules/rules09162626792.pdf>；<https://www.cftc.gov/filings/orgrules/rules09162626804.pdf>；<https://www.cftc.gov/filings/orgrules/rules09162626809.pdf>；<https://www.cftc.gov/filings/orgrules/rules09162626797.pdf>

### Coinbase Advanced 国际永续（非美国；2026-10-01 起经 Deribit 网关）及 2026-09-16 新费率体系

- **产品**：国际永续（USDC 保证金）；股指永续（如 US 500 Perp）
- **准入门槛**：按 30 日现货量、合格衍生品量或 USDC 余额三者中最有利的一项定档；第三方报道称每小时重算。Advanced 档的入门门槛从 $25,000 降到 $10,000（Investing.com 2026-09-16、Crypto Daily 2026-09-17）。按 USDC 余额定档（Crypto Daily 引用官方档位图）：Advanced 1 $50 万、Advanced 2 $100 万、Advanced 3 $500 万、VIP 1 $1000 万、VIP 2 $1500 万。VIP Status Match（在其它交易所月成交量超过 $50 万，提交近 30 日成交证明，换 60 天 VIP 费率，不对英国开放）来自 2024-02 的上线报道，现行条款无法在官方页面核实。
- **持续义务**：无报价义务，属于费率档制度
- **maker 费 / 返佣**：第三方报道（两家，均引用 Coinbase 官方博客）：在合格的国际永续市场，较高 VIP 档的 maker 返佣最多 0.4 bp，从哪一档开始未知；股指永续促销费率为 maker 0 bp、taker 1 bp，截止日期未知。官方开发文档里的 maker 0.00% / taker 0.03% 促销属于已经下线的 INTX 永续 API，2026-10-01 已终止，不能当作现行费率。
- **taker 费**：国际永续现行 taker 档表未取得；股指永续促销 1 bp（第三方报道）
- **申请方式**：自动定档；Status Match 在 Advanced 费用页提交（未核实，也未提交）
- **官方条款的地区与验证要求**：仅限部分非美国司法辖区，美国居民不能用。
- **来源日期**：费率改革 2026-09-16 生效（Investing.com 2026-09-16、Crypto Daily 2026-09-17）；开发文档写明 INTX 永续 API 于 2026-10-01 终止
- **可信度**：低：0.4 bp 返佣和档位门槛只来自第三方报道，官方页面返回 403，无法核实；0/3 bp 促销已失效。
- **来源**：<https://docs.cdp.coinbase.com/coinbase-app/advanced-trade-apis/guides/perpetual>；<https://docs.cdp.coinbase.com/coinbase-app/advanced-trade-apis/guides/derivatives/overview>；<https://cryptodaily.co.uk/2026/09/coinbase-advanced-fees-usdc-vip-tiers>；<https://www.investing.com/news/cryptocurrency-news/coinbase-cuts-trading-fees-for-active-users-on-advanced-platform-432SI-4904040>；<https://www.theblock.co/news/markets/2024-02-01-coinbase-targets-vip-crypto-traders-at-rival-exchanges-with-no-fee-promo-275609>；<https://www.coinbase.com/advanced-vip>

### Coinbase Advanced 美国现货费率档（2026-09-16 起）

- **产品**：美国现货
- **准入门槛**：30 日成交量（第三方整理）：Intro $0、Adv1 $1 万、Adv2 $5 万、Adv3 $25 万、VIP1 $100 万、VIP2 $500 万、VIP3 $2000 万、VIP4–8 $5000 万至 $10 亿
- **持续义务**：无
- **maker 费 / 返佣**：各档 maker：0.50% / 0.35% / 0.15% / 0.10% / 0.06% / 0.04% / 0.01% / VIP4–8 为 0%；没有负 maker 费。入门档 0.50%/0.90% 和 VIP8 的 0/2 bp 与 Investing.com 一致。
- **taker 费**：各档 taker：0.90% / 0.75% / 0.30% / 0.15% / 0.10% / 0.06% / 0.05% / VIP4–8 从 0.04% 降到 0.02%
- **申请方式**：自动定档
- **官方条款的地区与验证要求**：美国可用（上表是美国费率；欧盟、英国和其它地区的入门档费率不同）
- **来源日期**：2026-09-16 生效；cryptoresearch.news 页面 2026-11-07 更新
- **可信度**：低：第三方整理，官方 help 页返回 403。
- **来源**：<https://cryptoresearch.news/guides/coinbase-advanced-fees>；<https://www.investing.com/news/cryptocurrency-news/coinbase-cuts-trading-fees-for-active-users-on-advanced-platform-432SI-4904040>

### Coinbase International Exchange Liquidity Program（INTX 已关闭，大概率失效）

- **产品**：INTX 永续与现货
- **准入门槛**：按上月成交占比、平均 OI 或 USDC 余额每月评定。以下仅来自上一位研究员给的搜索摘要：现货 Tier 1 要求成交占比超过 5.0%、平均 OI 超过 $4000 万或 USDC 超过 $1 亿；Tier 3 要求超过 1.0%、$1000 万或 $5000 万。
- **持续义务**：按月重新评档
- **maker 费 / 返佣**：摘要显示 Tier 1 maker -0.5 bp，Tier 3 maker -0.2 bp，费率表写 2023-12-01 生效。本次核查打不开原页（403），无法复核。
- **taker 费**：未取得
- **申请方式**：自动按月评定
- **官方条款的地区与验证要求**：只限非美国，美国居民不可用。2026-10-01 起 INTX 停止交易、只读，业务迁到 Deribit，由 Coinbase Bermuda 作为机构客户的经纪商、托管方和主要对手方（CryptoSlate 2026-10-02）。
- **来源日期**：help 页日期未取得；迁移于 2026-10-01 完成
- **可信度**：低：数字无法复核，计划大概率随 INTX 关闭而失效。
- **来源**：<https://help.coinbase.com/en/international-exchange/trading-deposits-withdrawals/international-exchange-liquidity-program>；<https://cryptoslate.com/coinbase-completes-deribit-switch-ending-international-exchange-trading/>；<https://docs.cdp.coinbase.com/coinbase-app/advanced-trade-apis/guides/derivatives/overview>

### Coinbase Exchange（机构现货）Liquidity Program，仅作参考

- **产品**：Coinbase Exchange 现货
- **准入门槛**：2024-06 版（已用原文核对）：Tier 4 须占全所 maker 量或调整后 maker 量的 0.8% 以上，或占 taker 量的 0.7% 以上；Tier 3 须 1.5% 以上；Tier 2 须满足 Tier 3 条件且占全所成交量 2.5% 以上；Tier 1 须满足 Tier 2 条件且占全所成交量 7% 以上。Jumpstart 可以用其它交易所的现货成交证明申请，但同样要达到 0.8% 或 1.5% 的份额，每个客户只能用一次，每年 1 月 1 日和 7 月 1 日刷新。在 CDE 表现达标的参与者，可能自动获得 Tier 2 或 Tier 3 费率。
- **持续义务**：按月评定；有保级 exception policy（向客户经理申请，使用 intro 费率的客户不能用），次数原文未写明
- **maker 费 / 返佣**：各档 maker 都是 0.00%，没有返佣（2024-06 版）
- **taker 费**：Tier 4 0.0375%、Tier 3 0.0275%、Tier 2 0.0170%、Tier 1 0.0110%
- **申请方式**：sales@coinbase.com 或客户经理；CDE 相关咨询 futures.sales@coinbase.com
- **官方条款的地区与验证要求**：机构账户
- **来源日期**：2024-06（已过时）；新版 PDF 所在域名无法解析，官方页返回 403
- **可信度**：低：数字是旧版，但 2024 版内容已核实。
- **来源**：<https://assets.ctfassets.net/c5bd0wqjc7v0/6ddhv7HYqyfShZoKHeadTE/227364068b33dd77b7e886f4451abc6e/Coinbase_Exchange_Liquidity_Program_Overview_June_2024.pdf>；<https://www.coinbase.com/exchange/liquidity-program>

**未能确认**

- CDE Perp Futures MMP 和 Anchor Partner 的激励形式和金额：有没有负费率、返多少 bp（公开版已涂黑）
- CDE 各计划的报价义务：在线时间、最大价差、最小挂单量（已涂黑）
- CDE 各 MMP 2026-11-30 到期后会不会续期、续期后收不收新人（截至 2026-11-11 没有检索到续期申报）
- Coinbase Financial Markets（FCM）对美国永续式期货收多少佣金（官方页返回 403）
- Coinbase Advanced 国际永续迁到 Deribit 网关后的现行 maker/taker 档表，0.4 bp 返佣从哪一档开始、对应多少成交量或 USDC 余额（官方页返回 403）
- 股指永续 0/1 bp 促销的截止日期
- VIP Status Match 现在是否还有效、条款是否变了
- INTX Liquidity Program 迁到 Deribit 后是否保留，以及 Deribit 对 Coinbase 客户的做市计划（未查）
- Coinbase Exchange 现货 Liquidity Program 现行版（2025-12 之后）的数字
- CDE 做市协议（Market Maker 费率 $0.07/张）的签约门槛

## 六、美国受监管场所与链上永续


### Hyperliquid 永续基础费率档 + Maker Rebate 档

- **产品**：Hyperliquid 链上永续（USDC 保证金；HIP-3 市场与 aligned quote asset 另有系数）
- **准入门槛**：基础档按 14 日加权成交量，现货成交量按 2 倍计入：0 档无门槛，其后为 >5M、>25M、>100M、>500M、>2B、>7B。返佣档按 14 日加权 maker 成交量占比：>0.5%、>1.5%、>3.0%。官方页面没有写明占比的分母。无需申请。
- **持续义务**：无报价义务。返佣档按滚动 14 日占比自动调整，费用按 UTC 日终结算。
- **maker 费 / 返佣**：基础 maker 费依次为 0.015%、0.012%、0.008%、0.004%（1.5、1.2、0.8、0.4 bp），>500M 起为 0。返佣：占比 >0.5% 为 -0.001%（-0.1 bp），>1.5% 为 -0.2 bp，>3.0% 为 -0.3 bp。aligned quote asset 的 maker 返佣「好 50%」，推算最多约 -0.45 bp（这是推算，不是官方数字）。HYPE 质押折扣 5%–40%（>10 至 >500,000 HYPE），例如 Diamond 在 0 档的 maker 费为 0.9 bp。HIP-3 growth mode 下费用和返佣均减 90%。Outcome 交易不支持返佣。
- **taker 费**：0–6 档依次为 4.5、4.0、3.5、3.0、2.8、2.6、2.4 bp（0.045% 至 0.024%）。aligned quote asset 的 taker 费低 20%。
- **申请方式**：无需申请，自动生效。
- **官方条款的地区与验证要求**：无 KYC。官方条款原文仍未取到：hyperliquid.xyz/terms 返回 403，gitbook 上的 terms-of-use 页面为 404。多家第三方称其条款把居住、身处或注册在美国的人以及美国公民列为 Restricted Persons，前端做地理封锁；第三方引用的条款更新日期互相矛盾（2025-01-26 和 2026-06-15）。美国居民应视为不可用。
- **来源日期**：费率页于 2026-11-11 抓取核对，页面没有日期
- **可信度**：费率：高（官方文档已逐项核对）。地区限制：中（仅有第三方来源）。
- **来源**：<https://hyperliquid.gitbook.io/hyperliquid-docs/trading/fees>；<https://www.coinperps.com/learn/hyperliquid-restricted-countries>；<https://www.datawallet.com/crypto/is-hyperliquid-available-in-the-usa>

### dYdX Chain 费率档（另含 50% 交易返还）

- **产品**：dYdX v4 永续（USDC 保证金，各市场统一费率）
- **准入门槛**：按 30 日成交量分档：<$1M、≥$1M、≥$5M、≥$25M、≥$50M、≥$100M、≥$200M。官方页面没有市场份额要求。
- **持续义务**：无报价义务。费率档可经治理调整，以前端 Fees 页为准。
- **maker 费 / 返佣**：1.0、1.0、0.5、0、0 bp；≥$100M 为 -0.7 bp，≥$200M 为 -1.1 bp。质押折扣只适用于净正费用，不适用于返佣。另外，官方页面写道治理已把交易奖励的 C 系数设为 0，交易者「每笔成交后直接获得 50% 交易返还」。返还的币种、是否覆盖 maker 费、是否有上限，页面都没有写明，不能直接当作 maker 费减半。
- **taker 费**：5.0、4.5、4.0、3.5、3.0、2.5、2.5 bp。
- **申请方式**：无需申请。
- **官方条款的地区与验证要求**：官方帮助中心（2026-04-23）写明：dYdX Operations Services Ltd. 运营的前端（如 dydx.trade）不对美国、加拿大、英国及受制裁国家（如伊朗、朝鲜）开放，列表「包括但不限于」，访问时检查 IP。该页没有提到 VPN 条款（原稿说条款禁止 VPN，本页无法印证）。美国居民不可用。
- **来源日期**：费率页抓取于 2026-11-11，无日期；地区页 2026-04-23
- **可信度**：费率：高。地区限制：高。50% 交易返还的细节：低。
- **来源**：<https://docs.dydx.xyz/concepts/trading/rewards>；<https://help.dydx.trade/en/articles/166970-geo-restrictions-site-access>

### Gemini Derivatives 费率档

- **产品**：Gemini 永续/衍生品（费用以 GUSD 计）
- **准入门槛**：按 30 日成交量（全部订单簿合计，不含稳定币交易对）：$0、≥$10k、≥$50k、≥$5M、≥$10M、≥$50M、≥$100M。每日约 UTC 2:00 重算。
- **持续义务**：费率页没有提及做市计划或报价义务。
- **maker 费 / 返佣**：0.02%、0.02%、0.02%、0.01%、0.00%（2、2、2、1、0 bp）；≥$50M 和 ≥$100M 为 -0.01%（-1 bp）。
- **taker 费**：7、6、5、4、4、4、3 bp。
- **申请方式**：无需申请；没有找到公开的永续做市计划。
- **官方条款的地区与验证要求**：支持页返回 403，原文未能核对。按搜索摘要，交易者须居住或注册在 Gemini Derivatives 开放的国家，不能身处美国，也不能是美国人。美国居民不可用。
- **来源日期**：费率表标注 2026-09-01 生效
- **可信度**：费率：高。地区限制：中（官方页 403）。
- **来源**：<https://www.gemini.com/fees/derivative-fees-table>；<https://support.gemini.com/hc/en-us/articles/12086543664283-What-are-the-eligibility-requirements-for-trading-perpetuals>

### Gemini 预测市场 Maker Rebate Program

- **产品**：Gemini Predictions 事件合约（含「Crypto and Commodities」类），不是永续
- **准入门槛**：无成交量门槛。须为挂单成交，成交价在 $0.20–$0.80 之间，且合约于 2026-03-18 及以后上市。
- **持续义务**：无明确报价义务。
- **maker 费 / 返佣**：返佣 = 返佣率 × taker 费率 × C × P × (1−P)，上限为成交名义额的 5%，向下取整到分，每日美东 17:00 以美元发放。Crypto and Commodities 类返佣率：2026-04-09 至 06-10 为 0.70，06-11 起为 0.30。这是事件合约的价格机制，不能换算成永续的 bp 返佣。
- **taker 费**：页面没有给出数值。
- **申请方式**：页面没有描述报名流程。
- **官方条款的地区与验证要求**：页面没有说明。
- **来源日期**：抓取于 2026-11-11，页面无日期（页脚 © 2026）
- **可信度**：中（条款已核对，但与永续做市无关）
- **来源**：<https://developer.gemini.com/prediction-markets/maker-rebate-program>

### Kalshi 永续合约费率表（Perpetual Futures Fee Schedule）

- **产品**：Kalshi 加密永续（美元结算，CFTC 监管的 DCM）
- **准入门槛**：按 30 日「永续 + 预测市场」成交量（含 maker 和 taker）分档：$0、≥$100K、≥$300K、≥$1M、≥$3M、≥$10M、≥$30M、≥$100M、≥$300M、≥$1,000M、≥$3,000M。maker 第 6–10 档也可凭永续 maker 成交量占比达档（≥0.1%、0.3%、1.0%、3.0%、10.0%）。
- **持续义务**：费率表本身没有报价义务。
- **maker 费 / 返佣**：5.0、4.0、3.2、2.4、2.0、1.6、1.4、1.2、1.0、0.8、0.6 bp。没有任何返佣档。
- **taker 费**：12.0、10.0、8.0、6.0、5.0、4.0、3.5、3.2、3.0、2.8、2.6 bp。
- **申请方式**：自动适用于自清算会员的交易者和 FCM 客户（本次备案把适用范围扩到 FCM 客户）。
- **官方条款的地区与验证要求**：CFTC 监管的美国交易所。帮助页（2026-07-24）没有列出州限制或 KYC 细节，本次未核实。
- **来源日期**：CFTC 备案 2026-06-24，最早于 2026-07-08 收盘后生效；帮助页 2026-07-24
- **可信度**：费率：高（已从 PDF 原文核对）。是否为当前最新版：中。
- **来源**：<https://www.cftc.gov/filings/orgrules/rules0624267243.pdf>；<https://help.kalshi.com/en/articles/16071417-perps-fees-explained>；<https://kalshi.com/fee-schedule>

### Bitnomial Participant Liquidity Incentive Program（BTNL 2025-28）

- **产品**：BUS、PBUC（永续 BTC Centi）、ETUD、PETUD（永续 ETH Deci）
- **准入门槛**：最多 5 名，先到先得。申请时须已在过去 5 天内提供流动性，标准未量化。须为 Exchange Participant 并获直接市场接入授权（按原稿，本次未逐条核对）。
- **持续义务**：保密。
- **maker 费 / 返佣**：激励放在保密的 Exhibit 2 中，未公开。
- **taker 费**：未公开（官方费率页未找到）。
- **申请方式**：按原稿为发邮件到 help@exchange.bitnomial.com（本次未联系、未核实该地址）。
- **官方条款的地区与验证要求**：美国 CFTC 监管 DCM；具体资格未核实。
- **来源日期**：备案 2025-09-16，2025-10-01 生效。原文期限写「2025-10-01 开始，2025-04-01 到期」，已核实是原文笔误，现状不明。
- **可信度**：条款：高。是否仍在运行：低。
- **来源**：<https://bitnomial.com/exchange/regulatory/cftc/rule-filings/25-028.pdf>

### CME Micro Cryptocurrency Futures Market Maker Program

- **产品**：CME Globex 上的 MBT、MET、MSL、MXP 微型加密期货（按张计费，不是 bp）
- **准入门槛**：人数不限，会员和非会员均可。由 CME 工作人员按 Exhibit 1 标准选定。
- **持续义务**：在规定时段占比内按预定买卖价差和最小报价量双边报价，数值未公开。
- **maker 费 / 返佣**：达标后获得「预定激励」，数值未公开。
- **taker 费**：未核实（按张计费）。
- **申请方式**：联系 CME；公开文件没有申请表。
- **官方条款的地区与验证要求**：美国受监管期货，须经 FCM 开户。
- **来源日期**：CFTC 备案 2026-07-16，修改于 2026-08-01 生效；期限 2025-02-01 至 2027-01-31（由原来的 2026-07-31 延长）
- **可信度**：条款框架：高。激励数值：无。
- **来源**：<https://www.cftc.gov/filings/orgrules/rules07162610502.pdf>

### Crypto.com | Derivatives North America（CDNA）Macro Markets Volume Incentive Program

- **产品**：CDNA 上的 macro markets 事件合约与衍生品（含加密、商品、外汇、指数；天气、气候类等排除）
- **准入门槛**：自愿参加。须达到每周最低成交量门槛（数值保密，在 Exhibit B）。被动单（挂单）与主动单分开计量，从不合并。
- **持续义务**：无报价义务，无最短期限。
- **maker 费 / 返佣**：返还已付手续费的一定百分比，按周成交量分档，百分比保密。性质是减免手续费，不是负费率。
- **taker 费**：未公开。
- **申请方式**：未写明报名方式，细节在保密附件。
- **官方条款的地区与验证要求**：美国 DCM；具体资格未核实。
- **来源日期**：CFTC 备案 2026-09-16；期限 2026-09-30 至 2027-10-31
- **可信度**：中
- **来源**：<https://www.cftc.gov/filings/orgrules/rules09162626774.pdf>

### Coinbase Derivatives Perp Futures Market Maker Program（#2026-52，补充，不在原清单内）

- **产品**：BIP、ETP、SLP、XPP 等 25 种 nano 及其它永续风格期货（含 HYP、BNB 等）
- **准入门槛**：Eligible Participant 申请，经交易所批准。首期（2025-07-21 至 2026-01-31）不限人数；首期内交易过至少 1 张 BIP 或 ETP 的参与者享有续期保留资格。续期期间的准入细节部分涂黑。
- **持续义务**：报价要求已涂黑。
- **maker 费 / 返佣**：已涂黑。
- **taker 费**：未核实。
- **申请方式**：向交易所提交申请（本次未提交）。
- **官方条款的地区与验证要求**：美国 DCM，经 FCM 开户。
- **来源日期**：备案 2026-09-16，修改于 2026-10-01 生效。当前期限 2026-06-08 至 2026-11-30，距今约 19 天到期，续期未知。
- **可信度**：中
- **来源**：<https://www.cftc.gov/filings/orgrules/rules09162626786.pdf>

**未能确认**

- CME、Bitnomial、Coinbase Derivatives、CDNA 的激励金额、报价义务数值和门槛（均为保密或涂黑）。
- CME 微型加密期货的标准每张费用，以及换算成 bp 后的数值。
- Bitnomial 官方费率页，以及其激励计划当前是否仍在运行；help@exchange.bitnomial.com 这一联系方式本次未核实。
- CDNA 永续或期货的 maker/taker 费率，以及零售用户能否参与。
- Hyperliquid 官方条款原文中的受限地区列表和条款版本日期；maker 返佣占比的分母定义。
- dYdX「50% 交易返还」的币种、是否覆盖 maker 费、上限和有效期。
- Gemini 衍生品资格页官方原文（403）及完整国家列表；EU/EEA 用户的计费币种。
- Kalshi 永续是否有独立的做市计划；州限制与 KYC 细节；kalshi.com/fee-schedule 当前版本是否与 2026-06-24 备案一致；当前是否有促销。
- Coinbase Derivatives Perp MMP 在 2026-11-30 到期后是否续期。
- 是否可凭其它交易所的成交证明申请：公开文件均未提及。
- 当前是否有 maker 零费促销及截止日期：除 Gemini 预测市场的返佣率时间表外，本次没有找到。
