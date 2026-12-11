# Evolith

Evolith 是一个原生可训练的 Coding Agent Harness。模型权重保持冻结，优化器通过客观任务结果搜索可执行的 Harness Genome。Genome 可以更换上下文算法、工具接口、调度方式和控制流，并按模型与供应商身份导出 Profile。

## 快速开始

在 Linux x86-64 或 AArch64 上安装稳定版 Rust、Python 3.10+、Bubblewrap 和 util-linux。命令工具和基准执行需要内核允许用户命名空间，且 Bubblewrap 支持 `--disable-userns` 和 `--size`。基准启动时会实际测试隔离环境。

```bash
cargo build --release --locked
export PATH="$PWD/target/release:$PATH"
mkdir -p "$HOME/evolith-runs"
cp benchmark/model.example.json "$HOME/evolith-runs/model.json"
```

把模型配置中的 `base_url`、`id`、`provider` 和 `context_limit` 改为实际值。从环境注入 `HARNESS_API_KEY`。Base URL 应包含服务要求的路径前缀，例如 `/v1`。对支持推理内容续传的服务，可设置 `echo_reasoning`，启用后只在会话内存中保存该字段。价格可留空。启用美元预算时，填写服务商实际费率，单位为每百万 Token 的微美元。例如每百万输入 Token 收费 1 美元，对应 `input_micro_usd_per_million: 1000000`。另有 `output_micro_usd_per_million` 和可选的 `cached_input_micro_usd_per_million`。

### 运行和训练

```bash
evolith run --model "$HOME/evolith-runs/model.json" \
  --workdir /path/to/disposable-project \
  --task "修复当前项目的编译错误" --allow-edit --allow-command \
  --trace "$HOME/evolith-runs/baseline.jsonl" --progress

evolith probe --model "$HOME/evolith-runs/model.json" \
  --state "$HOME/evolith-runs/probes" \
  --budget-tokens 2000000 --budget-usd 1 --budget-seconds 600 --budget-requests 80

evolith train --model "$HOME/evolith-runs/model.json" --suite benchmark/coding.json \
  --state "$HOME/evolith-runs/training-1" --optimizer evolutionary --generations 3 --seed 42 \
  --budget-tokens 10000000 --budget-usd 5 --budget-seconds 3600 --budget-requests 300 \
  --tokens-per-run 250000 --seconds-per-run 90 --concurrency 2 --repeats 2

evolith run --model "$HOME/evolith-runs/model.json" \
  --profile "$HOME/evolith-runs/training-1/profile.json" \
  --workdir /path/to/disposable-project \
  --task "为配置读取错误补充回归测试" --allow-edit --allow-command \
  --trace "$HOME/evolith-runs/profile-run.jsonl"
```

活体实验需指定 Token、估算美元、墙钟时间和请求次数预算。示例预算用于演示参数，准入按模型配置中的上下文、输出上限和单位费用保守预留。普通 Coding Agent 会话使用 `run` 或 TUI 自己的运行限额。

训练依次运行 Probe、基线、多代搜索、验证和独立晋升评估。用 `--optimizer random` 做对照，或使用 `coordinate`、`evolutionary`、`halving`、`bandit`、`llm-guided`。产物包含 `generations.json`、`fingerprint.json`、`report.json`、`profile.json`、候选 Genome、JSONL 和 SQLite 台账。用原 `--state` 和同一实验配置继续执行，可提高总预算以恢复准入。中断试验保留预留额度并在新工作区重跑。已有同模型同 Genome 的探测报告可通过 `--probe-report` 复用。

最终研究留出集单独运行。以下示例显式测量 `heldout`，报告与晋升评估分开保存。

```bash
evolith evaluate --model "$HOME/evolith-runs/model.json" \
  --profile "$HOME/evolith-runs/training-1/profile.json" \
  --suite benchmark/coding.json --split heldout --state "$HOME/evolith-runs/eval" \
  --budget-tokens 2000000 --budget-usd 1 --budget-seconds 600 --budget-requests 80

evolith profile import "$HOME/evolith-runs/training-1/profile.json"
evolith profile list
evolith profile compare PROFILE_ID OTHER_PROFILE_ID
evolith profile export PROFILE_ID exported-profile.json
evolith profile rollback PROFILE_ID
```

Profile 导入会校验结构、内容哈希和模型配置，并保存为 Challenger。通过 `--profile` 可显式执行指定文件，通过 Model Store 手动选择日常版本。CLI 管理实验也可以直接固定到 Model Store Checkpoint。

```bash
evolith experiment start deepseek experiment-spec.json
evolith experiment show EXPERIMENT_ID
evolith experiment save-candidate EXPERIMENT_ID
evolith export-experiment --state "$HOME/evolith-runs/training-1" --output experiment.zip
evolith model-store golden MODEL_ID CHECKPOINT_ID
evolith model-store strategy MODEL_ID refactor CHECKPOINT_ID
evolith run --model deepseek --strategy refactor --workdir /path/to/project \
  --task "完成模块迁移并运行测试" --trace refactor.jsonl
```

实验规格与 TUI 表单共享同一字段。最小示例为 `{"budget_micro_usd":5000000,"budget_tokens":10000000,"budget_requests":300,"budget_seconds":3600,"repeats":2}`。使用 `activation: "activate_if_unlocked"` 时，独立晋升通过后才可能更新 Champion。

### 轨迹

```bash
evolith trace inspect SESSION.jsonl --event model_response
evolith trace inspect TRIAL.jsonl --event acceptance
evolith trace compare SESSION_A.jsonl SESSION_B.jsonl
evolith trace export SESSION.jsonl EXPORTED.jsonl
evolith trace replay SESSION_WITH_PAYLOADS.jsonl
```

默认记录策略、状态、计量、响应元数据和文件变更指纹。运行时通过 `--trace-payloads` 保存用于回放的经过脱敏的请求、响应与工具数据。仅在可保留源代码的环境启用此选项，凭据识别覆盖已知环境变量和常见格式。回放使用已记录的模型响应和工具结果，并重新执行 Genome 的上下文及控制流。需要重新调用供应商时，以 `trace rerun SESSION.jsonl --workdir PATH --output NEW.jsonl` 运行，复原起始工作区并传入初次运行时的工具权限选项。直接续跑使用原来的 `run` 参数加 `--resume`，要求轨迹最后一条已写入事件为可恢复的检查点。中断在请求或工具批次中间时，应从可信工作区快照启动新会话。

`--allow-edit` 和 `--allow-command` 默认关闭。启用命令后，沙箱中的程序可以读取所挂载的工作区。两项权限同时启用时，程序也可写其中的文件。使用独立、无凭据的工作区。基准工具与评估进程采用不同的执行权限和文件可见范围。

## 开发验证

```bash
cargo fmt --check
cargo clippy --locked --all-targets -- -D warnings
cargo test --locked
cargo build --locked
python3 -m unittest discover -s tests -v
```

集成测试通过本地确定性 SSE 服务调用同一运行时路径，实际执行工具、隔离代码和评估任务。测试传输生成的报告及 Profile 标记为 `deterministic_test`。基准分数只用于验证路径。实验设计、沙箱边界与后续实现范围见 [实验方法](docs/experiments.md) 和 [架构决策](docs/architecture.md)。

## 许可证

Evolith 源码采用 [Mozilla Public License 2.0](LICENSE)。

## 终端交互界面

在交互终端执行 `evolith` 或 `evolith tui`。通过 `--workdir PATH` 指定工作区，`--model MODEL` 接受模型别名、模型 ID 或连接配置 JSON 文件，`--session ID` 恢复已保存的交互会话。无终端时直接执行 `evolith` 会显示帮助，`run`、`train`、`benchmark` 和其他无头命令保持原接口。

```bash
evolith model-store add deepseek ./model.json
evolith tui --model deepseek --workdir /path/to/project
```

| 操作 | 快捷键或命令 |
| --- | --- |
| 发送、换行、撤销、重做 | Enter、Shift+Enter、Ctrl+Z、Ctrl+Y |
| 命令面板、选区复制、结束任务 | Ctrl+P、点选后输入 `/copy`、Ctrl+C |
| 取消当前请求、隐藏侧栏 | Alt+C、F12 |
| 配置模型和 Genome、切换会话 | `/model-add`、`/model-edit`、`/genome-edit`、`/sessions` |
| 配置锁、历史和激活 | `/lock`、`/checkpoints`、`/rollback ID`、`/golden ID` |
| 训练、评估、能力探测 | `/training-setup`、`/benchmark-setup`、`/probe-setup`、`/frontier-setup` |
| 试验控制和候选保存 | `/pause`、`/resume`、`/stop`、`/candidate`、`/profile-import FILE` |
| 任务专属版本 | `/strategy NAME ID`、`/new NAME` |
| 轨迹、Git、文件 | `/trace`、`/diff`、`/files [查询]` |
| 配置编辑、保存与预览 | Ctrl+E 外部编辑器、Ctrl+S 验证与保存 |
| 退出 | Ctrl+Q 或 `/exit` |

默认状态目录为 `${XDG_STATE_HOME:-$HOME/.local/state}/evolith`，可用 `EVOLITH_STATE_DIR` 指定。状态目录应位于工作区之外。配置中填凭据环境变量名，密钥由环境注入。模型可以按不同供应商和连接配置分别保存。更换活动模型或 Checkpoint 后，使用 `/new` 开始新的配置固定会话。运行中输入的新消息排队进入下一轮，已完成的用户和模型消息作为下一轮上下文。

配置编辑会保留草稿，Genome 编辑与导入默认保存为候选。用户可手动激活候选或回滚，模型锁一直保留。训练所得 Profile 通过 `/candidate` 保存为候选。训练配置的 `activation` 可选择 `manual`、`save_candidate` 或 `activate_if_unlocked`。自动激活要求晋升评估通过、模型未锁定、未归档，活动版本在试验期间保持原样。历史版本和未晋升的候选都可在 Checkpoints 查阅。交互过程中，编辑和命令默认需要用户审批。会话授权限定在同一路径或完全相同的 argv。持久权限规则可以在 Settings 中配置，拒绝优先。训练和 Benchmark 使用其固定的隔离权限，以保持可比较性。

`/pause` 和 `/stop` 在当前并发批次收尾后阻止新试验入队。暂停期间仍计墙钟时间。实验子进程可以在退出界面后继续运行，用 `/experiment ID` 在新 TUI 中重新查看。停止的训练可由同一台账续训。美元预算输入为微美元，如 5 美元填写 `5000000`。训练表单的 `search_space` 可覆盖搜索轴。例如 `{"temperature":[0.0,0.3]}`。候选保留策略支持 `pareto` 和 `quality`。

设置 `project_checkpoints: true` 可记录小型 Git 工作区的已跟踪文件差异。交互式 `/project-checkpoint` 先展示受影响文件，确认后仅恢复与该轮结束状态一致的路径。Git 暂存区与用户在任务前已有的内容会保留。大型树、软链接、子模块、未跟踪文件及权限无法确认的路径超出该机制的恢复范围。

### 终端截图

以下图像由运行中的 TUI 通过 PTY 捕获。模型与训练示例来自本地确定性测试服务。

![Evolith 对话界面](docs/images/evolith-agent.png)

![工具批准对话框](docs/images/evolith-approval.png)

![训练仪表盘](docs/images/evolith-training.png)
