# Evolith 架构决策

## ADR 001 · Rust 执行器与 Python 实验进程

Rust CLI 从 JSON Genome 解析策略，在 Tokio 上执行模型请求和工具调用，并输出版本化摘要与 JSONL 轨迹。Python 通过子进程调用同一 CLI，负责基准隔离、搜索、预算记账和 SQLite 检查点。两者只交换 JSON、退出状态和文件，不共享解释器或内存。

## ADR 002 · Genome 是带类型的状态图

每个阶段选择有独立版本的上下文和调度算法，显式声明各类观测对应的下一节点。工具别名和描述可变，执行能力由外部运行权限决定。运行时只处理模型调用、边界检查和状态变化。策略只能引用已安装的实现。未来生成的模块应通过独立构建和安全验证后加入注册表。

## ADR 003 · 分离执行与验收

工具命令在 Linux Bubblewrap 隔离环境中运行，宿主仅显式挂载系统工具和当前工作目录。原生 seccomp 拒绝 socket 和 io_uring 创建。基准从版本化输入生成独立工作区。可信验收器由编排进程读取，断言和期望结果留在宿主。被测代码在单独的只读沙箱中运行。评估允许任务声明哪些文件可改。

## ADR 004 · 结构化轨迹与提交边界

运行时事件经持久日志顺序写入。异步订阅者可消费脱敏元数据，订阅滞后时回看持久日志。轨迹记录模型请求、服务端模型及指纹、可见输出、工具、文件内容哈希、状态转换、验收及计量。敏感内容采用记录前剔除与脱敏。推理内容按供应商能力可在内存中续传，持久记录保留长度。无法产出完整重放素材的轨迹会被拒绝用于回放。

运行时在选择下一策略后写入检查点。恢复时核对工作区哈希、Genome、模型配置和权限，避免重复执行可能已产生副作用的工具。实验调度层在 SQLite 中预先登记每次试验的预算，再启动运行时。异常退出后可换工作区重跑，中断的预留花费仍计入预算。

## ADR 005 · 预算与权限独立于 Genome

API 请求在发出前以配置的上下文上限、输出上限及费率做保守预留，收到使用量后结算。缺少使用量或请求出错时继续按预留计入预算。超出声明上限的供应商响应会终止当次运行。费用是基于供应商返回使用量与配置费率的推算。供应商事后调整账单或缓存定价时，需要另外校准。CLI、基准套件和可信调度器负责最大请求数、总 Token、总美元、时间、并发与工作区权限。

文件工具限制相对路径、软链接、文件大小与遍历范围。编辑采用同目录原子替换。命令隔离使用 Bubblewrap 的用户、PID、IPC 和 UTS 命名空间，配合 socket 与 io_uring 的 seccomp 过滤、干净环境、磁盘单文件限制、临时目录容量、进程地址空间和超时。宿主的 `/usr` 被视为可信工具链。工作区需要独占且无凭据。宿主并发进程可写同一目录时，文件工具的路径检查与实际操作之间仍有竞态。更高信任隔离需要独占挂载和内核级路径约束。对资源攻击的加强项包括 cgroup 进程组限制、总磁盘配额和全作业内存上限。

## ADR 006 · 评价器作为可信控制面

基准任务的输入由受信任的套件清单生成。每次试验使用全新的临时工作区。验收时，源码以只读方式挂载，每个断言由单独的进程执行。宿主比较程序的 JSON 输出与期望值，并检查允许修改的路径及保留文件。隐藏期望值和库外文件均留在调度端。评估结果仅在试验结束后写回日志。

版本 1 的工具与策略实现随 Rust 二进制发布。规划中的 ABI 包括有版本的策略插件、抽象沙箱后端、可独立回放的文件差异以及对外部 Harness 的统一约束适配。

## ADR 007 · 交互界面消费同一个 Runtime

CLI 和 TUI 通过 `app::execute` 调用同一个 Runtime、Genome 和 Trace。无头工具权限在启动时确定。TUI 通过内存中的 oneshot 通道把用户批准交给 Runtime，模型文本、工具输出和沙箱没有该通道。工具执行已登记的批准和拒绝规则优先于新询问。流式文本和审批事件仅用于渲染；回放使用原有结构化记录。已确认的用户助手消息按完整会话轮次加入后续请求。工具批次运行期间进入编辑器的信息只在下一轮开始时提交。

## ADR 008 · 配置历史、会话和代码恢复分开存储

每个模型有独立的版本文件，更新经过文件锁和原子替换。活动版本指针、锁、来源及模型元数据共享该事务。候选保存保留父版本和内容哈希。自动化激活受锁约束，用户激活会校验候选配置及哈希，且不会改写版本历史。会话保存冻结的模型和 Genome，并记录每轮轨迹 ID。模型凭据由环境变量引用。代码恢复使用独立的目录，在用户显式操作时按文件指纹核对任务后的状态，不执行 Git reset，也不改动 Git 索引。

## ADR 009 · 终端和优化器之间使用结构化状态

TUI 启动编译时嵌入的优化器源码副本，使用独立进程、私有运行目录和原有 CLI JSON 协议。可运行算法仍由现有优化器实现。训练 UI 读取阶段状态文件、SQLite 账本和实际报告。暂停和停止是独立的控制文件事务，只在并发批次之间处置，任何未完成试验继续占用保守预算。模型工作目录不与可信状态树相交，优化器也不执行来自模型工作目录的 Python 代码。

终端通过 RAII 清理备用屏幕、鼠标和粘贴模式；事件接收与绘制解耦。输入、输出与彩色标记经独立处理，终端控制序列先剔除再渲染。只有用户发起的复制命令可发送固定协议的剪贴板写入，文本先净化并编码。

## ADR 010 · 试验反馈驱动多代候选

优化器在保持现有 Python 编排和 Rust 请求路径的前提下，从实际失败、Probe 和既往代际结果推导变异。候选去重散列排除展示名称。每一代只观察搜索集结果，计划与试验费用在 SQLite 中持久化。Token、价格、请求和墙钟准入在模型调用之前由可信调度器处理。工具、运行时权限和验收器由独立版本的程序控制。

## ADR 011 · 冻结挑战者后独立晋升

验证集选出唯一 Challenger。晋升评估将配对任务结果按项目汇总，检查回归、任务族、成本和时延。最终研究留出集保留给单独评估。Model Store 的自动激活事务校验父版本、激活代数、模型身份与锁，活动指针先切换再切回也会使自动晋升失效。用户可以设置 Golden 与任务名，现有会话仍读取启动时固定的 Checkpoint。第三方 Profile 验证内容和连接身份后进入候选历史。

## ADR 012 · 会话内策略切换和代码候选

阶段声明工具子集、首次工具菜单、提示位置、阶段输出上限及采样参数。重复批次和请求余量可以触发已随整个 Genome 评估的转移。Trace 保留转移原因，回放把同一图应用于记录的输入，当前会话不写回 Model Store。证据选择和排名模块保留完整历史轮次，包括成对的工具调用与结果。

代码候选使用版本化的 `ranked@1` 表达式 ABI。编译器把受限纯函数转换成原生解释的表达式树。隔离试验执行静态校验后的代码与安全测试，正式 Runtime 仅解释有界树。新增排名表达式保留为待审核候选。解释器访问三个轮次特征，生命周期与 Rust 可信边界分开。

## ADR: native platform boundary

`src/platform.rs` contains native file, lock, path, Python, and signal primitives.
`src/sandbox/{linux,windows,macos}.rs` separates the OS isolation mechanisms from
the shared command protocol. The existing Linux isolation implementation is
retained. Windows uses a Less Privileged AppContainer and Job Object; macOS uses
the deprecated Seatbelt compatibility launcher with mandatory runtime checks.
The latter cannot yet support subprocess chains, and Windows does not yet enforce
a hard disk quota. Capability failures block execution; no backend falls back to
a normal host subprocess. See [platform compatibility](platforms.md) for precise
security boundaries, validation status and installer requirements.
