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
  --state "$HOME/evolith-runs/probes"

evolith train --model "$HOME/evolith-runs/model.json" --suite benchmark/coding.json \
  --state "$HOME/evolith-runs/training-1" --optimizer random --seed 42 \
  --budget-tokens 10000000 --budget-usd 5 --budget-seconds 3600 \
  --tokens-per-run 250000 --seconds-per-run 90 --concurrency 2 --repeats 2

evolith run --model "$HOME/evolith-runs/model.json" \
  --profile "$HOME/evolith-runs/training-1/profile.json" \
  --workdir /path/to/disposable-project \
  --task "为配置读取错误补充回归测试" --allow-edit --allow-command \
  --trace "$HOME/evolith-runs/profile-run.jsonl"
```

`benchmark` 可单独执行指定切分。训练产物包括 `report.json`、`profile.json`、验证过的候选 Genome、JSONL 和 SQLite 台账。训练中断后，用原有 `--state` 和同一实验配置继续执行。保守额度不足时，可以增加总预算再续跑。已提交的试验会复用。对于中断且可能已计费的调用，台账保留预留额度，重新试验时创建新的工作区。需要基于能力探测偏置搜索时，为 `train` 提供 `--probe-report`。

```bash
evolith evaluate --model "$HOME/evolith-runs/model.json" \
  --profile "$HOME/evolith-runs/training-1/profile.json" \
  --suite benchmark/coding.json --split heldout --state "$HOME/evolith-runs/eval"

evolith profile import "$HOME/evolith-runs/training-1/profile.json"
evolith profile list
evolith profile compare PROFILE_ID OTHER_PROFILE_ID
evolith profile export PROFILE_ID exported-profile.json
evolith profile rollback PROFILE_ID
```

Profile 仓库保留不可变版本，导入或回滚会更新相同模型身份与运行模式的活动指针。执行任务时通过 `--profile` 显式指定要使用的文件。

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
