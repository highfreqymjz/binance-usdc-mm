# SOLUSDC 队列研究

本地基于 1a589f0，保留此前工作区修改。东京隔离目录使用上一轮已校验公开研究程序，未部署本地 Rust 改动。采集后按可见时钟前瞻重放，不代表在线推理延迟。old1 至 old4 为 audit15、audit16、tokyo-public、pressure/new。顺序扩展训练，每段仅使用之前的完整标签，最后一段 test 独立。250/1000 毫秒分别不重叠，两个期限共用同一市场，买卖两侧也不独立。

每个起点在原买一或卖一累加同价同侧 nq，不计其他价成交或撤单。Q 为起点可见量，D 为累计量。qty 是 D，depletion 为 min(D/Q,1)，touch 表示 D>0，cross 表示 D>Q，full 表示 D≥2Q。后者以一整队作为库存单位，不是建议下单量。wait_ms 和 release_ms 为到 cross 和 full 的受限等待，未达到记至观察终点。持多库存读 ask，持空读 bid。adverse 是穿透条件下起点到期末的不利中价位移，post 改用第一笔穿透前最后可见中价，正值为不利，单位 tick。缺 nq 的相关路径不可评。fresh_ 仅保留窗口内交易所 T 严格晚于起点 UTC 的可见打印，时钟偏差及聚合先后仍未知。

各侧和期限独立。history 是历史经验分布，book 使用两侧深度、失衡、价差，recent 再加同衰减指数成交、深度增减、不利跳动率，joint 再加对应 M3 条件期望计数。用训练样本中秩的欧氏距离平方倒数对完整路径加权，精确匹配取其极限，无带宽、截断、伪样本或应急替代值。该距离选择属于研究假设，增量包含邻近权重改变，不能作因果解释。条件标签在同一分布内按穿透事件重新归一，无质量为未知。score.csv 中 loss 为 MSE，二元事件即 Brier，gain 为相对上一列模型误差下降百分比，空白表示无可识别分母。诊断表不用于生产决策。

在解压目录运行下列命令（Python 3.10+，NumPy），原始旧批次另存，已附其窗口特征。
```
(cd new && tar xzf capture.tar.gz)
python3 -B verification/study_pressure.py new test
python3 -B verification/study_queue.py old1 old2 old3 old4 test
python3 -B verification/study_queue.py --fresh old1 old2 old3 old4 test
python3 -B read.py test
```
