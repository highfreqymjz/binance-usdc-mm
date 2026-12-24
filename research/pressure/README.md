# SOLUSDC 公开事件压力研究

audit15、audit16、prior 为旧样本，holdout 为东京独立采集。使用研究版 Rust 可见时钟，Python 在采集后按当时可见数据重放。没有真实挂单或模拟排队。M3 使用每段首次安装的核衰减速度，重新估计联合系数。frozen 只冻结首次拟合系数。recent 为相同核速度的指数事件率均值。无拟合的起点不填补。

250 和 1000 表示毫秒，各自取完整不重叠窗口。每个窗口两行，0 卖一、1 买一。summary.csv 中 total_auc 评价双侧合计事件有无，side_auc 只评价两侧计数不等时哪侧更多。skill 单位百分数，相对累计历史均值的平方误差降幅。sensitivity.txt 依次为样本、毫秒、窗口数、活跃窗口数、成交活跃 AUC 相对 recent 之差和逐次去掉一个连续分钟后的差值范围。敏感性分析不代表置信区间。

conditional.csv 以盘口失衡和侧别为基础，依次加入近期成交、深度减少、价格跳动相对历史均值的强度和 Hawkes 对应预测。等权最小二乘。旧段逐段留出，仅 holdout 完全向前。increment_loss 是加入 Hawkes 后平方误差下降百分比。conditional 只看原价位出现对应公开主动成交的侧窗口，edge 是方向调整的期末中价相对原挂价差，单位 tick。volume_loss 按该价位正常成交量加权。不含手续费、排位或延迟。selected.json 单独评价实际期限，skill 为小数。

从压缩包根目录以 Python 3.10+ 和 NumPy、SciPy 重算新样本及汇总：
```
mkdir -p verification
cp source/*.py verification/
export PYTHONPATH=.
(cd new && tar xzf capture.tar.gz)
python3 -B verification/study_pressure.py new holdout
python3 -B selected.py holdout
python3 -B table.py
python3 -B conditional.py
python3 -B sensitivity.py
```
旧样本包含评分明细，原始采集另存。m3.patch 仅含 joint_price 及其测试修改。
