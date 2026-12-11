# Evolith 实验方法

## 搜索与晋升

固定模型和供应商配置、任务版本、起始工作区、工具权限与单次资源上限。训练先运行基线 Probe，在训练集测量当前 Genome，然后按所选优化器生成候选。每代记录可复现的种子、父版本、失败观测、变异假设、结果和边际成本。SQLite 先提交试验预留，再发起请求。恢复从已提交的任务、代际计划和筛选结果继续。模型传输及供应商故障保留并计费，受影响的试验可在续跑时重测。Provider 模型名称和指纹的变化会阻止晋升。

| 优化器 | 搜索方式 |
| --- | --- |
| `random` | 固定起点上的随机对照，默认一代 |
| `coordinate` | 优先对已观测失败相关的坐标做单项变异 |
| `evolutionary` | 保留已测精英，从高评分父代衍生，交换精英的工具配置和采样设定 |
| `halving` | 同批候选逐步扩大共用任务子集，提前淘汰较弱者 |
| `bandit` | 按已观察到的成功率变化和试验次数分配变异机会 |
| `llm-guided` | 在同一台账内请模型排序改进假设，由隔离工作区的客观验收决定效果 |

全量训练结果按成功率、记账 Token 和耗时排序，也可筛选 Pareto 前沿。候选与原始基线一同进入验证集，选择完成后冻结单个 Challenger。晋升阶段按任务与重复序号配对比较 Challenger 和基线。每个项目计算其任务平均通过率差值，使用单侧精确符号检验评估项目胜负，阈值为 0.05。需要至少两轮重复，且项目平均差值为正。任务族负收益、文件边界违规或回归断言退步会阻止晋升。有价格和时延要求时填写 `--max-promotion-usd` 和 `--max-promotion-wall-ms`。置信证据不足、服务端版本缺失或漂移时保留当前 Champion。确定性用例只验证流程。

训练过程使用 `train`、`validation`、`promotion` 和可选 `probe`。研究留出集只在显式运行 `evaluate --split heldout` 或 `benchmark --split heldout` 时测量。内置任务和答案随代码公开，只用于验收。真实研究应在优化前固定项目分组、重复次数、质量指标及晋升标准，并将研究留出集清单独立保存。报告基准计费采用已配置的供应商费率和服务返回的使用量。项目级比较仍会受共享依赖和供应商版本影响，可跨时间段重复。

## 数据集

套件 JSON 版本为 1，支持内联 UTF-8 文件，或用 `git: {"repo":"本地仓库","commit":"完整提交哈希","paths":["src/a.py","src/b.py"]}` 从固定提交组装工作区。Git 路径相对于套件文件，单次实验使用所列路径的新副本。为任务设置 `project`、`family`、`difficulty`。同一项目的任务放在同一切分中。用 `mutable` 明确列出可改路径。

`python_function` 验收通过宿主发送单次输入并比较读到的 JSON。其他工程任务可以使用 `sandbox_script`，为每个测试提供受信任的 Python `script`，按退出码与宿主保留的 JSON `want` 判定结果。脚本可在隔离环境调用已安装的编译器和测试工具。源码目录只读，构建输出可写进 `/tmp`。被测代码看不到宿主断言清单和预期结果。可通过 `regression: true` 标记必须保留的行为。

## Fingerprint 和策略敏感度

`fingerprint.json` 保存模型身份、服务端版本、Runtime 哈希、预算和各探测样本。成功率 Wilson 区间是描述统计。同一个任务的重复样本仍存在相关性。轻量 Probe 涵盖指令、结构化回答、长上下文、工具和错误恢复。并行批次、重复行为、过早结束和其它异常由可观察轨迹派生。Context 丢失、过度规划等因果假设需要受控干预与对照试验。

用 `frontier` 固定一组 Genome，交叉测量不同请求数、Token 和运行时间配置。计划 JSON 的 `levels` 包含 `requests`、`tokens_per_run`、`seconds_per_run`，`genomes` 将对照组名映射到文件或内联 Genome。支持人为定义 Prompt、工具、上下文、控制流和完整策略消融。JSON 报告保留任务级结果、任务族、难度、计量及 Pareto 前沿，TUI 可查看成本和成功率分布。

```bash
evolith frontier --model "$HOME/evolith-runs/model.json" \
  --plan ablation.json --split validation --state frontier-run \
  --budget-tokens 10000000 --budget-usd 5 --budget-seconds 3600 --budget-requests 300
```

跨模型迁移用 `evaluate --profile PROFILE --transfer` 运行 A 原版、A 迁移、B 原版、B 迁移四个条件，比较同一模型内部的配对差异，再估计模型之间的交互效应。外部 Harness 的可比评估仍需要各自的权限、预算和使用量适配器。

## 代码策略候选

`evolith strategy --source score.py --state strategy-check` 接受一个纯函数。

```python
def score(age, successful_tools, edited):
    return 8 * edited + 2 * successful_tools - age
```

编译器支持小整数、三个只读特征、加减乘与 `a if x > y else b`。静态验证后，函数在隔离环境构建并运行测试向量，验证网络和文件边界。产物是原生 `ranked@1` 策略的表达式树、候选 Genome 与固定资源的消融计划。用 `frontier --plan` 运行消融并检查报告，然后手动审核保存的 Checkpoint。也可在 `llm-guided` 搜索中显式启用 `--code-candidates`。模型提案走相同编译和隔离验证，进入普通候选评估。携带新排名表达式的候选只能人工选择。策略接口当前覆盖上下文排序，运行时只读取有界的轮次特征。

## 下一次实测

用 DeepSeek-V4.1-Flash-1017 在已核实费率及协议的供应商路由上运行第一组多项目、多重复的真实训练。保存各阶段端到端验收、请求量、价格和服务端模型标识。DeepSeek-V4-Pro 由有独立预算的研究者安排。
