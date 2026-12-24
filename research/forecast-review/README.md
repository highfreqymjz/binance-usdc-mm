# SOLUSDC 公开标签复核

研究版 1a589f0b，旧采集 audit15 和 audit16。保留所有行，不将缺测填零。将 high freq 目录路径作为第一个脚本的参数，依次运行 review.py、trace.py、sensitivity.py，使用 Python 3 和 NumPy。逐行 CSV 时间戳为纳秒整数，导入电子表格时请作为文本。原始采集和研究仓库不在包内。后两个脚本仅需本包数据。

summary.csv 中 M1 和 M2 分别为盘口失衡和旧采集的 x，joint 表示 M1 加研究版顺序残差回归，与 M3 无关。前三个模型百分比以中价平方损失为基准，increment_pct 以同样起点的 M1 平方损失为基准。disjoint 先按起点贪心选择不重叠窗口，然后取预测可用交集。训练始终使用当时已经可见的全部已结算标签。dynamic 表示具有动态响应字段的样本数。

trace 文件的 index 从零开始。n 是过往已结算、M1 可用且正交化特征非零的行数。zz 为过往特征平方和，coef 为残差回归系数，leverage 是当前特征平方除以 zz。gain 是相对 M1 的平方误差减少量，单位 tick²。sensitivity.csv 在相同起点把 delta 除以 1 + leverage，比较加入当前特征平方的效果。高杠杆分组仅供诊断，不用于准入。所有结果都是既有数据的事后分析，无法代替新行情验证。
