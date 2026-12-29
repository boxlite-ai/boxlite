**Status:** Proposed

# 百万盒：Rust API 和 Runner 的非交互式 `exec` 设计

## TL;DR

百万盒的原生 Rust API 已有 `exec` 路由，但设计基线中请求会返回 501，Runner 的正式协议也没有执行方法。**首版只支持显式 `sync=true`，不做 attach。** 兼容验收从旧 SDK 获取 Box 开始，覆盖原路径、参数、结果和错误。首版忽略调用方传入的 `BOXLITE_EXECUTOR`，见下文“环境变量与执行位置”。

**建议每条命令仍经过 API。** API 核验访问权后，通过复用的私网连接交给主库确认持有该 Box 的 Runner（下称“原机”）。旧版显式同步已经用一次 POST 取回结果，多一次 WebSocket 升级的是 Python、Node 的默认路径。是否值得把结果转发拆出去，取决于实测的带宽占用和并发等待量。

## 先解决哪种调用

以一个已经运行的 Box 为例。调用方执行 `pwd` 要的是退出码和输出，命令运行期间没有输入，也不需要重新接入终端。即使换成跑两分钟的测试，只要调用方设置了足够的超时时间并愿意等到结束，需求仍然相同。

**兼容基准是 [Box OpenAPI 的 `startExecution` 同步分支][operation] 和现有云端对外行为。** API 与 Runner 的私网协议可以重做。不分配终端，不开放实时输入、信号或窗口调整。需要离线取结果的命令，见下文“长命令与断线”。

| 调用 | 旧云端行为 | 新版首版行为 |
| --- | --- | --- |
| Python `box.exec("pwd", sync=True)`、Node `box.exec("pwd", [], undefined, { sync: true })`、Rust `exec_sync` | 等待完成，HTTP 200 | 支持；仅在确认原机有能力时下发 |
| Python、Node 的 `SimpleBox.exec("pwd")` 默认调用 | 先拿 ID，再自动连 WebSocket，即使上层只收集结果 | 启动前明确拒绝；直接改成同步会引入超时和输出截断 |
| `exec` 返回可交互的 `Execution`、按 ID 接回会话 | HTTP 201，再 attach | 留给会话设计；不返回无法使用的句柄 |
| 带合法 `Idempotency-Key` 的同步请求 | 以调用者、操作、键和输入识别重试 | 首次登记起保留记录 24 小时；只有已保存的成功响应可以回放 |
| 已停止的 Box | 受云端自动唤醒策略约束 | 按 Box 的 `auto_resume` 策略处理；当前原生 Create 返回 `false`，此时返回 409 |

`sync` 的协议默认值仍为 `false`。首版不能承接异步流量，不能把旧服务的所有 `/exec` 请求直接切过来。省略 `sync` 或传 `false` 时返回 501 `unsupported`，严禁启动进程或自动唤醒。客户端原本要拿一个可交互的句柄，悄悄改成同步会改变超时、输出和输入行为。

## 旧版实际做了什么

源码基线：2026-12-28 的 [`main` · `9aef9cdfb`][old] 和 [`milion-boxes` · `0037a3462`][new]。以下是源码和测试用例的对照，未测量线上延迟。旧服务按远程调用分析，本地 SDK 直接使用 Runtime。

图 1 对比同一条 `pwd`。`RestBox` 是 SDK 的 Rust 远程实现，`apps/api` 是 NestJS 服务，`apps/runner` 是 Go 服务，`BoxImpl` 是本地 Rust 引擎。假设客户端已缓存服务端能力、没有指定 `user`，省略建连和错误分支。

<picture>
  <source media="(prefers-color-scheme: dark)" srcset="assets/million-boxes-exec/remote-exec-dark.png">
  <img src="assets/million-boxes-exec/remote-exec.png" alt="旧同步调用一次 POST 即返回结果；默认调用收到 201 后，SDK 还需经过 API 发起 WebSocket 升级。">
</picture>

*图 1 · 旧版两条远程路径。注意下半段：第二次请求出现在命令启动之后，升级失败也不能重发命令。[时序图源文件](assets/million-boxes-exec/remote-exec.mmd)*

- **客户端。** [Python][py] 和 [Node][node] 默认 `sync=false`。[RestBox][rest] 收到 201 后自动调用 `attach_ws`；连接中断会探测状态，按原 `execution_id` 尝试恢复。显式同步走 200，首次先查 `/v1/config`，指定 `user` 时每次另查实时能力，避免以错误用户执行。
- **API。** [HTTP 代理][proxy] 检查组织、写权限、商业准入和余额。已启动快照命中能省掉完整 Box 查询；活动更新有节流，按策略唤醒，再定位 Runner。[WebSocket 升级][ws] 有自己的认证、查找和代理过程。连接建立后 API 持续转发数据，不逐帧重做授权。
- **Runner。** [同步分支][go-controller] 经 [Go `Cmd.Exec`][go-sdk]、[C FFI][ffi] 调用 Rust `exec_sync`，跳过会话管理。异步分支由 [ExecManager][manager] 持有句柄、分别读两路输出、等待退出，支持查状态、按 ID 找回仍存活的进程和清理。
- **断线。** [attach][go-attach] 同时只允许一个连接。Go 缓存每路最近 256 KiB，慢读者还可能丢块；默认断线保护 5 分钟、逐步关停的宽限 30 秒、普通受管会话最长 24 小时。尾部回放无法保证拿回完整输出。
- **重放。** 旧 API 对显式 `Idempotency-Key` 有[请求指纹及响应回放][replay]，记录期 24 小时，[序列化的响应上限为 1 MiB][replay-store]。普通同步 SDK 请求没有自动附带该键。执行 ID、请求跟踪 ID 和幂等键各有用途。

所以，图 1 上半段已经是一次 POST。相对旧版默认路径可以省掉一次外部请求、第二次鉴权定位和一次升级；相对旧版显式同步，**外部请求数没有减少**。旧 API 的缓存还可能比下文首版少读一次主库，实际收益要分开测。

## API 和 WebSocket 分开选

每次执行都要回答两个问题：这次访问还允许吗？输出要经过哪些进程？把二者分开，才能判断省下的是授权查询、网络往返，还是结果转发带宽。

| 方案 | 对一条 `pwd` 的影响 | 取舍 |
| --- | --- | --- |
| **由现有 API 核验并转发一次，原机返回结果** | 一次公开请求，复用内网连接；API 仍收发全部结果 | **首选**。复用现有鉴权、路由和私网入口，无需新增公网服务 |
| 每条命令先向 API 换票，再发给执行入口 | 两次公开请求；可把大结果移出 API | 短命令不划算，且仍需防止旧票在撤权后被使用 |
| SDK 持可复用短票，走独立执行入口 | 票有效时可以绕过 API 进程 | 只认票会留下撤权窗口；入口自行读主库则保留了核验成本，还需维护另一套对外服务 |
| 同一 POST 连续返回输出事件 | 一次请求，能早看第一行，需处理慢读、断流和终帧 | 有实时日志需求时再选。[E2B 的 Start][e2b] 使用服务端流，[SDK][e2b-sdk] 把启动和重新连接分开 |
| POST 后再建双向 WebSocket | 能持续输入、关闭 stdin、发控制消息 | 留给交互会话。[Kubernetes RemoteCommand v5][k8s] 专门定义了单路关闭，双向传输确有用途 |

**撤权反例。** 10:00:00 签发一张 60 秒的票，10:00:01 删除意图已提交，原机尚未收到 Destroy。10:00:02 新发的命令带着有效票，VM 仍在运行。只验签、只看本机状态，或只看可能因切主回退的缓存，都会放行这条命令。

因此首版每次新访问都查 PostgreSQL 主库（下称 PG）。现有 [Runner 私网监听][listener]只接受本环境 API 的客户端证书，公网 SDK 也无法直连私网地址。不能把 Runner 地址或内部证书交给 SDK。

如果实测结果转发挤占了 API 的带宽、连接或 CPU，可让公网网关按路径把 `/exec` 直接转给独立的执行服务。该服务复用同一套授权与路由逻辑，使用自己的受信身份访问原机。SDK 仍只发一次请求，通用 API 进程不再搬运输出；PG 核验和结果转发的成本仍在。

## 新版缺口和请求路径

原生 [HTTP 路由][http] 已区分 200 和 201，但 [`Boxes::exec`][boxes] 返回 `501 exec_unavailable`，`SYNC_EXEC=false`，默认 attach 拒绝访问。[原生 Runner 入口][main] 使用 `cp_runner::next::Runner`；[正式协议][dispatch] 只有生命周期、确认和查询等消息，[`Instance`][runtime] 也没有执行接口。

有两处容易看错：[原型测试][proto-test] 的 `Method::Exec` 使用另一套协议；[原生 Runner 测试][native-test] 在拿到实例后直接调用引擎探测启动 ID。两者都没有走通原生 HTTPS 到 guest 的 `exec`。

图 2 用 `Boxes` 代表原生 API，`next::Runner` 代表持有实例的 Rust 进程，`GuestServer` 是虚拟机内的服务。以已建连、按 ID 调用、无幂等键、返回小结果为例，图中核验和执行是拟新增的路径。

<picture>
  <source media="(prefers-color-scheme: dark)" srcset="assets/million-boxes-exec/native-exec-dark.png">
  <img src="assets/million-boxes-exec/native-exec.png" alt="API 核实权限、归属和原机地址，Runner 登记活动后在指定实例执行，收齐退出状态和输出后返回 JSON。">
</picture>

*图 2 · 建议的同步路径。PG 查询在派发前结束。即使请求不带幂等键，`RunnerStore` 仍需从 Redis 读取宿主登记、快照和账本。虚拟机内的 `ExecStream` 不要求 SDK 建 WebSocket。[时序图源文件](assets/million-boxes-exec/native-exec.mmd)*

### 1. API 只把新请求交给正式实例

1. **核验身份和归属。** 在 HTTP 层识别确切路由，按旧入口顺序解析请求体，再检查单一 Bearer 和组织前缀。给 API 的 `Access` 增加执行授权方法。API 密钥请求用一次基于密钥摘要的主库查询合并 [Accounts 的凭据条件][accounts] 和 [LifecycleStore 的归属条件][owner]。分别返回授权结果、唯一匹配的完整 Box ID（可空）、状态和归属。不要用运行状态或商业准入过滤掉已识别的 ID。取完快照即归还 PG 连接。
2. **决定是否执行。** 普通组织密钥须有效，调用者仍是成员且具备 `write:boxes`，组织未停用。沿用 [Quota 的负余额视图][balance]，未就绪时限时等待，超时拒绝。带键请求此时先比较指纹、处理重放，再对外报告 Box 查找或业务校验结果，顺序见下文。无键请求直接做业务校验。
3. **解析原机。** 每次实际启动命令都要求目标唯一、`STARTED`、实例和版本有效，且没有 `delete_requested` 或 `target_version > box_version` 的生命周期意图。需要唤醒时先走生命周期 Start，完成后重新核验。采用快照中的 `runner_id`、`instance_id`、`owner_version`、`box_version`、`run_epoch`，不能套用[生命周期变更的版本加一逻辑][pin]。用 [RunnerStore::host][route-host] 解析当前进程与私网地址，检查执行能力、区域、登记期限和账本代次。缺失、过期或不匹配就拒绝，禁止换机执行。
4. **一次派发。** 按 [RunnerLinks][links] 复用双向 TLS 身份验证。请求携带上述绑定、`org_id`、`box_id`、`runner_process_id`、命令参数、最晚接收时间、执行时限和追踪 ID。Runner 核对 API 身份以及目标宿主、进程。密钥和摘要都留在 API。

现有[中间件][middleware]先认证再分路由，[凭据缓存][ttl]最长 30 秒，`Identity` 没有密钥摘要。若沿用缓存身份再只查 Box，就无法识别刚撤销的密钥。建议把 [Backend::exec][backend] 的身份参数改为由上述方法签发、只用于本次请求的授权结果，包含调用者和目标实例。现有 `Action` 枚举没有 `Exec`，执行权限单独检查。查询只选必要字段，避免拉取整份 `creation_response`。

**系统管理员。** 旧入口从[密钥][key-role]或 [JWT][jwt-role] 确认用户的系统角色。[组织守卫][org-guard]与[权限守卫][permission-guard]允许系统管理员显式选定其他组织，免成员和普通密钥的权限检查。新查询须保留这个分支；直接内连接 `organization_user` 会误拒绝没有该组织成员记录的管理员。角色以本次查到的有效身份为准。目标组织仍须有效，按目标组织核验商业准入、余额和 Box 归属，隔离幂等记录。普通用户和机器凭据不能借用管理员权限。

**ID 与名称。** 旧 [BoxService][lookup] 在组织内先精确匹配 ID，找不到再匹配名称。原生 [Create][spec] 允许名称含点，[生命周期表][schema] 只在创建回包中保存名称。建议在写入创建结果的同一事务中保存可空的 `name` 列，按组织、区域和名称建索引，存量从 `creation_response.body.name` 回填并核对后再开放名称访问。ID 命中后若已撤权或不可运行，不改查同名 Box。名称查找涵盖已停实例，最多取两个有效候选；重名报 409 `invalid_state` 并提示用 ID，不猜测目标。发给 Runner 的始终是完整 ID。

**停止与唤醒。** [公开接口][operation] 描述了自动启动，旧云端还检查 [Box 的 `auto_resume` 策略][resume]。当前原生 Create 只产生 `auto_resume=false` 的 Box，保持其默认值。若引入允许唤醒的 Box，必须先支持由 API 发起或等待原机 Start，再对原 Box ID 重新核验权限、状态和新代次；失败不得派发命令。唤醒不占命令本身的时限，但受客户端总时限约束。未接通该路径之前，不能迁入依赖自动唤醒的 Box。

**撤权的分界点是本次主库授权查询的快照。** 删除意图提交后才取得快照的访问一律拒绝。之前已获准的在途请求还要通过原机检查；若原机尚未收到删除，仍可能启动。限制授权到原机接收的时间，过期拒绝。

若产品要求删除返回时连已获准的在途命令都绝不能启动，删除还需等原机确认已阻止启动，或等所有在途授权确定失效。本稿采用新访问立即撤权的约束，保留删除的现有等待范围。

### 2. Runner 把执行绑定到一次运行

`owner_version` 标识归属，`box_version` 标识生命周期版本，`run_epoch` 标识这一轮启动。Stop 后再 Start 可以沿用同一 `instance_id`，所以只对实例 ID 不够。Runner 进程重启还会换 `runner_process_id`。

- **在内存里核对。** 给 [Activity][activity] 的本机运行记录补齐组织、归属和生命周期版本。用已提交到本机 `instance` 的值更新，创建时取本地初始归属版本。Start 成功、Stop 失败后恢复运行，以及[重启恢复][observations]都要同步版本；同一代次保留已有使用数。现有 `running()` 对已存在项只解除阻止，不能照搬。
- **短暂占用修改权。** 先获取独立的执行并发和字节额度。由 Runner 管理的执行任务用同一个 [`Owner::claim`][scheduler] 与 Stop、Destroy、恢复操作互斥，核对完整绑定，在 `Activity::enter` 中检查 `blocked` 并增加使用数。争用时限时等待或在启动前拒绝。命令运行期间不占修改权、启动名额或数据库连接。
- **明确谁能取消。** 执行任务在释放修改权前，与 [RPC 取消通知][rpc-cancel]争取同一次状态变更：从等待接管只能变成已取消或已接管。等待任务被销毁也要触发取消。取消先到就撤销已有活动登记、归还额度，不启动。独立任务已接管活动守卫和原时限，取消就只结束等待。禁止先检查取消再异步移交。手动 Stop、Destroy、运行身份失效和命令超时仍可中断执行。
- **只使用本次运行。** 扩展 `next::Instance`，按完整 `instance_id` 取句柄。只查 ID 缓存和 [`box_by_id`][exact-id]，保留引擎对并发删除的检查。当前 [`LocalRuntime::get(id, false)`][local-get] 是查完才比对 ID，不能保证只查 ID。新增的本地执行入口在 Runtime 生命周期锁内复核 `Running`、已验证的 shim、`RunnerLaunch::Started(run_epoch)` 和取消状态。沿用 [`existing_live_state_locked`][live] 的只接回路径，禁止隐式开机或重跑主命令。
- **防止误停。** 执行任务持有 Runner 的 `Access`，直到确认主进程退出且两路输出已收完或已停止收集。自动停止沿用 `try_stop` 的同锁检查，静默命令同样受保护。无法确认退出时的交接见下文。

图 2 中的本地检查必须落在实际执行入口。[普通 `BoxImpl::exec`][impl] 会经过 [`live_state_for_exec`][boot]，可能唤醒已停的 Box。先查一次 `info()` 再调用普通 `exec_sync`，两步间若发生停机，仍有误启动风险。

**连接也要绑定到这次运行。** [guest 的 socket 路径][socket]可在 Stop 后复用。[普通 Portal 连接][channel]的连接器能按原路径再次拨号。若第 7 次运行的请求通过检查后才断链，重新拨号就可能把命令首次投递到第 8 次运行。

1. 在 Runtime 生命周期锁内，取该实例、本次 `run_epoch` 和已核实的 shim 对应的专用连接与取消令牌。冷连接在锁内限时完成实际的 Unix socket 连接，失败即拒绝。交给 tonic 的连接器及其所有副本共享一条已连通的流，合计只能取走一次，均不能按路径重拨。
2. 释放锁后，在每条新连接上用 [guest `Ping`][guest-info] 确认支持下文的同步执行和清理契约，再通过同一连接发送带同步模式的 `ExecStream`。旧 guest 可能忽略不认识的字段，缺少能力证明必须拒绝。停机时取消并作废该连接，发送前复核取消状态。锁不跨越命令启动握手和运行期。
3. 断链后，原请求不得从连接池另取连接启动。新请求或按原 ID 查询、等待、终止时如需建连，必须重新在锁内核实原实例、运行代次和 shim 身份。任一不符就结束旧操作。

**VM 已运行，容器还没启动。** [Runner 可以先报告运行中][report-running]，此时 [Runtime 还在后台启动容器][background-start]。重新接回 VM 时，[本地已启动标记][adopt-start]也不能证明容器主进程已运行。同步路径在创建用户进程**之前**按以下规则处理：

- 由 guest 在原容器的创建流程中检查 [zygote 管理的真实状态][container-state]。容器正在运行且主进程存活，才允许[创建用户进程][tenant]。
- 若容器仍是首次 `Created`，只有 Runner 已确认对应的 Create 或 Start 生效，且本地[启动标记][launch-mark]与这次 [`start_for_epoch`][start-epoch] 的实例和代次一致，才可完成这一次启动。授权随内部请求传入，不能从 `Running` 单独推断。与后台启动串行，启动完成后再核实状态和剩余时间。仅预备容器、缺少授权、主进程已退出或状态不明时，拒绝创建用户进程。
- 同步路径禁用[创建失败后再启动并重试][revive]。[状态查询失败][container-check]也会让 `is_running()` 返回假，而[组装句柄失败][handle-error]可能发生在进程创建之后。两者都不能证明用户命令尚未执行。

| 并发顺序 | 结果 |
| --- | --- |
| `exec` 已登记，过期的自动停止请求到达 | `users > 0`，跳过本次自动停止；结束时按最后活动重新计算 |
| 手动 Stop 已接单，迟到的 `exec` 到达 | 原机已阻止新访问，拒绝；不等下次 Start |
| 旧请求指向第 7 次运行，实例已进入第 8 次 | 即使地址和实例 ID 相同也拒绝；旧任务退出不得减少第 8 次运行的使用数 |
| Runner 正在恢复、进程退出或退役 | 拒绝新执行；区分只禁止新增绑定的调度排空，存量 Box 不因创建名额耗尽而停止服务 |

`exec` 不改变 Box 归属、运行代次或资源预留。给 `RunnerRequest` / `RunnerResponse` 增加独立的执行消息，不走生命周期操作的 `Submit` / `PollRunner`，不写操作日志或容量事件。心跳仍按现有方式合并有变化的活动时间。

RPC 回包要分别表达**执行进度和失败原因**。进度区分启动前拒绝、已取得退出状态和输出、命令超时、结果未知。错误保留发生阶段及具体类别，不能直接套用[生命周期的 `RuntimeError` 转换][runtime-error]把多种原因合并为 `Unknown`。回包携带请求 ID、Runner 进程和运行代次供 API 核对；拿到 guest 的执行 ID 后一并带回。核对失败按结果未知处理。

### 3. Runtime 负责输出和确定的退出状态

复用 [Runtime 的同步语义][sync]：按 `command` 和 `args` 执行，不自动套 shell；关闭 stdin，并行排空 stdout、stderr。沿用逐路 UTF-8 解码，再按解码后字节数保留各自的前缀；上限切断字符时用替换字符收尾。超过上限继续读并丢弃，保留 guest 丢字节标记。

[GuestServer 分配执行 ID][guest-id]，普通命令不能指定 `execution_id`。首帧 [`Started` 也可能携带错误][started]，只有无错误且 ID 有效才接受它。参数错误可以明确拒绝；若 guest 在启动后登记失败，不能向调用方保证命令没执行过。

**创建进程的责任归 guest。** 现有 [zygote 创建调用][zygote]一旦开始，销毁 RPC 等待任务也不能撤回它。[执行 ID 预留的析构][reservation]仅释放预留；[登记失败时的清理][publish]也要求创建流程继续运行。同步路径须在提交创建前把预留和创建工作交给 guest 独立任务，断链不能取消这个任务。

Runner 在发送时传递命令的**剩余时间**。guest 从收到请求时按本地单调时钟扣除等待时间，在取得容器锁、[取得 zygote 通信锁][ipc]后及实际创建前检查期限。把同一个 guest 本地截止时间传给 zygote，排队和等待容器启动都不能重新计时。过期或已观察到取消且尚未提交时，放弃创建。Runner 的时限独立生效；跨 VM 的传输、取消和创建可能交错，客户端超时仍不保证命令没有启动。

| 创建结果 | guest 独立任务的责任 |
| --- | --- |
| 确认未提交或参数无效 | 释放预留，按原语义报告拒绝 |
| 明确收到命令不存在或不可执行的结果 | 保留[已结束的执行记录][rejected]，交付诊断和 127 或 126，无需终止进程 |
| 收到进程身份 | 接入回收器、发布记录、安装进程超时和输出清理任务，再报告 `Started`。若已断链也要关闭 stdin；已过期或发布失败时立即尝试终止，跟踪到确认退出或整盒停止 |
| 收到 [`Failed`][build-result] | 分别判断用户程序是否可能执行、子进程是否已退出。确认未执行且没有待回收进程时释放预留和名额；否则继续跟踪未退出的进程。执行结果无法确认时按未知处理，禁止重新创建 |
| 已提交，尚未返回或[创建回包丢失][ipc-reply] | 保留创建任务和预留，继续接收迟到结果。无法判定时报告结果未知，保留该代次的自动停止保护，禁止重新创建或按猜测的 PID 发信号 |

[准备工作目录失败][workdir-failure]时，用户程序尚未执行；[创建子进程后读取启动报告失败][report-failure]时，用户程序可能已经执行。现有[错误转换][build-error]把两者都写成 `Failed { error }`。同步路径要在失败处保留结构化的阶段、已取得的进程身份和退出证据，不能靠错误文本判断。尝试终止也不能证明已退出。

创建任务占用 guest 的并发名额，直至交接、确认无需继续跟踪或整盒停止。若通信故障使进程身份始终无法核实，保留最小跟踪信息并告警；名额用尽时拒绝新创建，不能无限累积任务。此时无法保证按进程清理，只能等后续核实或整盒停止。

[`ExecStream`][guest] 可以先报进程退出，再交付子进程仍在写的输出。也可能先读到 EOF，再收到退出码。两者收齐才能返回完整结果；超时覆盖启动、等待和收集。专用连接复用现有流事件格式，不开放面向用户的 attach。

[现有 Portal][portal] 有无界输出通道，[流失败][stream-error]时还可能把诊断写入 stderr，再按 ID 找回退出状态。建议在 Runner 专用路径上把截断收集放到通道入队前，将流错误与命令的 stderr 分开。退出码已知而输出缺失时标记受影响的流，无法确定哪一路则两路都标记。

专用路径不使用[普通 Portal 的旧协议回退][fallback]。已明确不支持同步模式或在 `Started` 前明确返回 `Unimplemented` 时，报告能力不支持，禁止换方法重发。其余断流有 ID 就查原 ID，没有就报告未知。现有 [Portal 在关闭时可能合成 `-1`][shutdown]，它与真实的信号 1 数值相同。专用路径必须保留状态来源，不能把关闭事件当成命令退出。

## 外部契约与失败处理

### 现有客户端如何调用

- **发现能力。** 保留[公开、免认证的 `GET /v1/config`][config] 和 `/api/v1/config`，不带组织前缀。原生中间件需在认证前精确匹配这两个 GET，不能扩大到其他路径。返回 `capabilities.sync_exec_enabled`、`exec_user_enabled`，`idempotency_operations` 包含 `startExecution`，`idempotency_key_lifetime` 为 `PT24H`。保持其他能力声明。只有具备这些能力的服务才能对外宣告支持；API 仍在派发前核实原机能力。
- **路由。** 保留 `POST /v1/boxes/{box_id}/exec`、`POST /v1/{prefix}/boxes/{box_id}/exec`，两种均接受 `/api` 前缀。[旧 SDK 的 `default`][prefix] 和省略前缀均使用认证上下文中的组织。密钥取所属组织；JWT 沿用 [`X-BoxLite-Organization-ID`][org-header] 选择组织。显式组织按授权结果核对；普通组织密钥不能跨组织。按路径段解码一次，允许合法名称中的点，拒绝路径穿越、分隔符和 NUL，不把用户输入拼入内部 URL。
- **先获取 Box。** 旧 SDK 的 [`runtime.get("build.test")`][sdk-get] 先 GET `/boxes/build.test`，再用返回的完整 ID [发起同步 POST][rest]。当前原生 [GET 路由][get-route] 不接受点号名称和 `default` 前缀。切换前，Box GET 必须在其原有读权限下支持相同的前缀和名称解析，返回旧 SDK 可解码的 `BoxResponse`。已有句柄可以跳过这次 GET；每次 POST 仍独立核验写权限。
- **明确返回空闲停止时间。** `auto_stop` 缺失时，[旧 SDK][idle-old] 解码为 0，[百万盒分支的 SDK][idle-new] 解码为 900 秒。[Box GET][get-body] 必须显式返回该 Box 实际的 `auto_stop`，包括禁用自动停止的 `0`。保留现有服务和 SDK 的默认值。
- **认证。** `Authorization: Bearer` 不变。原生 `Accounts` 直接支持 API 密钥。旧入口还接受[已配置的其他凭据来源][auth]；若目标环境启用这些来源，需要在受信认证层核验并提供同一调用者、组织和有效授权，禁止信任外部自报的身份头。未能验证的凭据类型不得切换到新入口。
- **请求。** 保持 JSON、原字段名和类型。旧云端的[普通 JSON 解析器][parser] 默认限制为 100 KiB，原生公共上限是 1 MiB。同步入口按旧云端 100 KiB 解码后上限验收；压缩、字符集和非法 JSON 的处理与旧解析器对照。其他路由不改。

示例：Box `a7d0b1321e9f` 已运行，工作目录为 `/tmp`。

```http
POST /v1/boxes/a7d0b1321e9f/exec HTTP/1.1
Authorization: Bearer <api-key>
Content-Type: application/json

{"command":"pwd","working_dir":"/tmp","sync":true}
```

```json
{"exit_code":0,"stdout":"/tmp\n","stderr":"","stdout_truncated":false,"stderr_truncated":false}
```

沿用[同步接口][openapi]：`timeout_seconds` 默认 30，范围 0.1–300 秒；`max_output_bytes` 每路默认 1,048,576，范围 1,024–10,485,760 字节。`args` 为字符串数组，`env` 为字符串映射，`working_dir` 为目录字符串，`tty` 默认 `false`。`user` 省略或为空使用 Box 默认用户，显式 `<name|uid>[:<group|gid>]` 无法解析时返回 400，不允许退回默认用户。

两端校验命令非空、参数类型、NUL 字符、环境变量名和大小限制。审计记录请求 ID、组织、Box、阶段、耗时、字节数和结果类别；不记录凭据、命令内容、环境变量、原始诊断或输出。

### 环境变量与执行位置

**首版忽略云端同步请求中的 `env.BOXLITE_EXECUTOR`，按省略处理。** 输入指纹仍按原始 JSON 计算。实际执行时只使用 Runtime 从本次运行取得的容器 ID，保留省略时[进程可见的默认值][env-pass]。不因这个变量拒绝请求，也不把外部值传给 guest 选择执行位置。本地 SDK 和 SSH 的行为不变。

**TODO：核实哪些调用方显式依赖这个变量。** [公开的 `env`][openapi] 没有保留这个名称。旧 [Go Runner][go-controller] 将它传给 SDK，[旧 Runtime][default-env] 只在调用者省略时补入 `container=<本容器 ID>`。因此，即使在每个进程里都能看到这个变量，也不能推断有生产客户端主动设置了它。

历史调查确认，普通命令和[内置 SSH](https://github.com/boxlite-ai/boxlite/blob/72c533d5140411fc5704b71f0c69e182d3757652/src/guest/src/service/ssh/bridge.rs#L335-L379) 都会选择容器。[#264](https://github.com/boxlite-ai/boxlite/issues/264) 和 [#358](https://github.com/boxlite-ai/boxlite/issues/358#issuecomment-4029673585) 有通过 CLI 或 Python 显式选择 guest 的排障记录，[#268](https://github.com/boxlite-ai/boxlite/pull/268) 修过该路径。[#682](https://github.com/boxlite-ai/boxlite/pull/682) 曾提议限制云端覆盖，已关闭且未合并。公开记录无法确认生产客户是否依赖覆盖。核实生产用量时，应在自动注入之前按来源统计显式设置的次数，避免采集环境原值和命令。

[旧 guest][executor] 可根据空串或 `guest` 直接在虚拟机内执行，也可按 ID 选择其他容器。无法识别的值会产生 [`spawn_failed`][selector-error]，经 [Portal][selector-map] 和 [Runner][sdk-map] 转为 500。新版一律在本容器执行，因此原来被拒绝的命令也可能产生副作用。调查时应区分内部注入、测试或原型和真实云端调用；仓库里没有显式调用不能证明生产中无人使用。

### 错误和重试

保持[云端错误结构][error-shape]与[既有错误码][error-codes]。旧 [HTTP 代理][flatten] 将 Runner 错误转成扁平结构，例如 408 返回 `{"error":"Request Timeout","message":"execution timed out","code":"timeout"}`，有 `boxId` 时保留。旧 [API 自身的异常][api-errors] 还带 `path`、`timestamp`、`statusCode`，按原条件保留 `boxId`、`progress`、`recoverable`、`jobStatus`。保留 `X-Request-Id`。原生公共错误处理只写 `code` 和 `message`，此路由从认证、限流到超时都要补齐对应字段。

| 情形 | 返回的结果 | 本次请求可能已执行命令 |
| --- | --- | --- |
| 正常退出、非零退出或收到信号 | 200，非零值原样保留，信号用负数，必要时附 `error_message` | 是 |
| [命令不可执行或找不到程序][refusal] | 200，`exit_code` 分别为 126、127；工作目录无效等故障仍走错误响应 | 否 |
| 参数类型或范围错误、`tty=true`、传入 stdin | 400 `invalid_argument` | 否 |
| `sync` 为 false 或缺省、原机明确不支持所请求能力 | 501 `unsupported`，在启动前拒绝 | 否 |
| 请求过大、不支持的编码 | 413 `invalid_argument`、415 `unsupported` | 否 |
| 凭据无效、无写权限、欠费 | 401 `unauthenticated`（`WWW-Authenticate: Bearer`）、403 `permission_denied`、403 `insufficient_balance` | 否 |
| 在授权组织内找不到目标、已删除 | 404 `not_found` | 否 |
| Box 已记录启动失败 | 按[已记录的原因][readiness]返回，例如 422 `image_pull_failed` 或 503 `engine_unavailable` | 否 |
| 派发前状态转换中、已停止且禁止唤醒、明确拒绝过期绑定 | 409 `invalid_state` | 否 |
| Runtime 明确报告 `Stopped` 或 `InvalidState` | 分别为 409 `stopped`、409 `invalid_state` | 按失败阶段判断 |
| API 已确认归属，原机却找不到实例；Runner 拒绝平台凭据 | 502 `upstream_unavailable`，不泄露平台凭据或原因 | 否 |
| 并发或内存预算不足、主库不可用、宿主登记不可用 | 429 `resource_exhausted`、503 `database_error`、503 `upstream_unavailable` | 否 |
| Runner 明确报告 guest RPC 故障、Runtime 已关闭、宿主资源不足，或旧 Runner 报 500 `upstream_unavailable` | 503 `upstream_unavailable` | 按失败阶段判断 |
| Runtime 数据库故障 | 503 `database_error` | 按失败阶段判断 |
| 其他内部错误，包括与命令时限无关的 I/O 超时 | 500 `internal` | 按失败阶段判断 |
| Runner 确认命令超时 | 沿用 408 `timeout`，有执行句柄时尝试终止 | 是 |
| API 派发后与 Runner 失联、响应无法核实 | 502 `upstream_unavailable`；上游等待超时为 504 `timeout`，已开始发送响应时只能断连 | 是 |

[旧 SDK][sdk-errors] 优先用 `code` 选择错误类型。例如两个 409 会分别解码为 `Stopped` 和 `InvalidState`。以[旧执行错误分类][classify]及其[通用映射][sdk-map]为准，保留 `execution_failed`、`engine_unavailable`、`network_unavailable` 等具体错误。按[旧同步错误用例][error-tests]核对失败阶段，不能凭消息含有 `timed out` 就返回 408。命令是否启动也不能只看 HTTP 状态码。

**禁止盲重试。** 例如追加一行文件后连接断开，重发 POST 会写两次。按 [RFC 9110 §9.2.2][retry]，代理和 API 不自动重发启动请求。旧 [SDK 的同步 POST][post] 使用通用 HTTP 客户端，[关闭重试和重定向的客户端][sdk-policy] 没有用于这条路径。入口必须直接处理请求，不能向旧 SDK 返回 307、308，也不能假定 SDK 会拒绝跳转。`request_id` 只做追踪，无键时客户端再发是新执行。临时依赖故障的 `Retry-After: 5` 不保证重发安全。

### 带 `Idempotency-Key` 的同步调用

旧云端[声明 `startExecution` 支持重放][discovery-test]。原生 HTTP 层校验了键却没有传给 `Exec`，需要补齐。无键请求跳过重放存储。带键请求要先区分两件事：**输入有没有变，目标还是不是同一个 Box。** `demo` 从 A 改指 B 时，输入指纹没变，但不能把 A 的结果返回给 B，也不能让 B 执行 A 的重试。

| 顺序 | API 的处理 | 对外结果与记录 |
| --- | --- | --- |
| 1. 解析请求体 | [先检查大小、编码和 JSON 语法][parse-order]，此时不校验命令参数 | 非法 JSON 等解析失败不占键，先于鉴权返回 |
| 2. 核验调用者和键 | 核实身份、组织、写权限，执行[路由余额检查][billing-guard]，再检查单一 UUID 和 JSON 请求体 | 失败不占键。重复键头、非法键或带键的非 JSON 请求体返回 400 `invalid_argument` |
| 3. 原子登记或读取 | 按环境、目标组织、调用者、`startExecution` 和原始键摘要隔离。通过 `cp-valkey` 在一个 Redis 键上比较指纹、检查状态、核对目标并决定执行权 | 新键写入 `pending`、随机持有者、指纹、同一 PG 快照中的完整 Box ID（无唯一目标时为空），到期时间为首次登记后 24 小时。已有键按下文处理 |
| 4. 业务校验 | 取得执行权后，先判断 Box 查找结果、商业准入、余额和运行条件。只有[明确标为无副作用的拒绝][no-effect]且尚未唤醒或派发，才能写 `retryable` | 例如商业准入未完成、此时复核余额不足、禁止唤醒的已停 Box。普通 404 等按[旧拦截器][replay-error]返回原错误并写 `unknown` |
| 5. 唤醒与派发 | 仅显式同步请求可按策略唤醒。核验原 ID、实例、原机能力和余额，校验同步命令参数，最多派发一次 | 参数错误、[可能已唤醒后的余额拒绝][last-balance]、超时、结果未确认或超出保存上限写 `unknown`。明确的平台故障另存标记。完整且可保存的 200 才能写 `complete` |

沿用[旧云端的检查顺序][proxy]：显式同步的命令字段由[旧 Runner][go-controller]校验，届时 API 可能已完成唤醒。新版可在派发前的同一阶段校验，保留错误优先级。首版对缺省或 `false` 的 `sync` 在任何唤醒前拒绝，不能借此绕过带键冲突检查。下述重放只适用于同步请求，不能从旧记录返回异步句柄。

**输入指纹。** 按[旧规则][fingerprint]规范化 `["POST", {"boxId":路径参数}, 查询参数, 解析后的原始 JSON 对象]`。路径参数用解码后的原 ID 或名称，排除组织前缀。名称改成完整 ID，即使指向同一 Box 也算输入改变。对象键排序，保留数组和重复查询值的顺序；省略字段与显式默认值不同。原生 [Create 指纹][create-hash]把路径参数固定为 `{}`，不能直接套用。

**已有键的判断顺序。** 身份、权限或入口余额检查失败时先拒绝。通过后，按以下顺序处理。四种状态都保留首次目标，心跳和重试不延期。

1. 输入不符一律返回 409 `idempotency_request_mismatch`，即使新目标不存在或参数越界。
2. 同输入的 `pending` 在预计完成时间内返回 409 `idempotency_in_progress`；超过该时间按未知结果处理。`unknown` 返回下文的 422 或 503。均不授予执行权。
3. 对 `retryable` 和 `complete`，在同一次 Redis 操作中比对当前 PG 快照的完整 ID 与首次 ID，再决定能否换持有者或读出结果。原目标已删除或不可见返回 404；名称不再唯一或已指向其他 Box 返回 409 `invalid_state`。首次 ID 为空时禁止补填，按结果未知处理。所有拒绝都保留原记录。
4. 目标一致时，只有 `retryable` 能换持有者并转回 `pending`。`complete` 复核余额后回放，Box 已停也可以，不查 Runner。旧入口[在通过鉴权后回放时复核余额][replay]，新版还要满足删除后立即撤权。

例如，首次对不存在的 `demo` 请求得到[普通 404][lookup]，记录没有目标且为 `unknown`。后来即使有人创建了 `demo`，同键同输入仍返回 422，不能补填新 ID。反之，若 A 因禁止唤醒被拒绝，显式启动 A 后，同键同输入可以执行一次。

**存什么。** 按[旧捕获规则][capture]保存完整 200（含非零退出）的状态、原始响应体、`Content-Type` 及存在时的 `Location`。响应体最多 783,360 字节，含 Base64 和元数据的序列化响应最多 1 MiB。超限仍将完整结果给首次调用方。增量捕获计入字节预算；不另存原始命令、环境或凭据。

**未收到登记回包。** API 立即放弃派发权，返回 503 `idempotency_storage_unavailable`。`cp-valkey` [轮转选择连接，底层写入可独立完成][valkey-write]。若连接 A 的登记还没执行，连接 B 上的清理就可能先查到空记录。外层超时不能触发这种清理。

独立登记任务等原写入确认，向请求移交执行权。移交和放弃只能有一个成功；已接手的请求负责记录最终结果。若放弃先发生，且从未唤醒或派发，用一次[按持有者清理][release-claim]的原子操作核实持有者匹配、仍为 `pending` 且无响应。新登记可删除；重新取得的记录恢复 `retryable`，保留原指纹、ID 和到期时间。底层返回 `UnknownWrite` 或无法证明顺序时，保留可能存在的记录，不重发登记。

**已登记但结果未确认。** 沿用[旧持有者检查][ownership]，执行期间每秒把预计完成时间刷新至当前时间加 5 秒。心跳过期不能接管。只有原持有者可在记录到期前对尚无响应的 `pending` 或 `unknown` 补写迟到的完整成功响应。首次命令超时仍返回 408；同键重试对未知结果返回 422 `idempotency_outcome_unknown`，明确平台故障或记录损坏时返回 503 同码，两者均不附 `Retry-After`。不能换新键自动重发。

**存储与迁移。** 使用不驱逐数据的存储，到期自动清理。[公开契约][key-spec]的保证随记录过期或丢失而结束，切主回退到 `retryable` 也可能重复执行。旧记录仍有效时，新旧入口须共用重放判断，或按调用方隔离至原窗口结束。无法验证原 Box 身份的旧记录不得在新入口回放或重新执行。

### 长命令与断线

在 300 秒内能等到结束的命令仍走图 2。同步请求断开后，带键请求只能尝试重放已保存的响应；无键请求没有事后取回输出的接口。

若需要提交后离线，建议单独约定**只取结果的异步调用**，不依赖 attach。借鉴 [Daytona 的启动和等待分离][daytona]，以下是后续建议，不改变首批接口：

1. 显式 `POST /v1/boxes/{id}/executions`，关闭 stdin，要求给出执行时限。确认 guest 接受命令后才返回 201、`execution_id` 和结果地址；不要把现有默认 `/exec` 导向它。
2. `GET /v1/boxes/{id}/executions/{execution_id}/result` 重新核验权限与归属，只等待原命令；运行中返回 202，完成返回 200 和同一结果结构。断线后只重试 GET。若初始 201 丢失且没有 ID，仍按结果未知处理。
3. 原机按组织、Box、实例、代次和执行 ID 保存有界结果。到期或进程重启丢失时明确报告不可用，不能把未找到当作未执行。[guest 的存活列表][discovery]不提供完成历史。是否需要跨重启保存、保存多久和可接受的结果总量，决定是否值得引入持久存储。

## 时间、内存和请求成本

**不要直接把同步结果塞进默认控制连接。** [原生 HTTP][limits] 默认最多 512 个并发请求、1 MiB 请求体、30 秒处理时间，当前返回 `Full<Bytes>`。[cp-rpc][rpc] 普通调用默认 5 秒、单帧 8 MiB。仅两路各 5 MiB 就能超过帧上限。

| 位置 | 首版建议 | 理由 |
| --- | --- | --- |
| API 与 Runner | 复用私网监听端口和 tarpc/prost，单独管理执行连接，限制连接数并回收空闲连接 | 大结果与生命周期确认、停止请求分开排队 |
| RPC 响应 | 仅 `Exec` 响应允许至 24 MiB，按编码长度检查；仅执行客户端放宽接收上限。请求和其他响应仍限 8 MiB | 容纳双路各 10 MiB 与有界诊断、协议字段；避免为分页另存结果 |
| HTTP 响应 | 使用专用结果类型，在收齐结果后分块编码同一个 JSON；慢读或断连时终止发送、释放预算 | 避免在 `Value`、整份转义 JSON 和发送缓冲中重复持有输出 |
| 并发 | API 预留生命周期请求与连接额度，Runner 分宿主和 Box 限制执行数；两端按请求的输出上限和复制开销预留字节 | 只限制命令条数无法防止大输出耗尽内存 |

执行连接沿用[宿主连接的复用条件][pool-key]：同一环境下，`runner_id`、`runner_process_id`、私网地址、事件流的 `stream_epoch` 和账本的 `ledger_epoch` 全部相同。不同 Box 可共享连接，各自的 `run_epoch` 随请求核验。

24 MiB 是建议值。当前 [RPC 编解码][codec] 收发共用一个帧上限，需分开限制读取和写入，再按消息类型检查编码长度。内部发送未转义的 UTF-8，限制诊断长度；JSON 在 API 侧生成。

两个流都输出需转义成 `\u0000` 的字节时，20 MiB 内容可膨胀到约 120 MiB。若 512 条命令都收满两路各 10 MiB，仅原始输出就是 **10 GiB**，尚未计入复制和队列。

### 谁负责按时结束响应

**时间预算示例，待验证。** `T` 为命令超时，从 Runner 开始处理该命令起算，包含本地准入、启动、等待和收集。对图 2 中已运行的 Box，以 API 收到请求头为零点，读请求、鉴权、路由和到达 Runner 共给 5 秒，迟到拒绝。RPC 最迟在 `T+15` 秒结束，HTTP 在 `T+25` 秒结束，给 [SDK 自发起 POST 起的 `T+30` 秒][sdk-timeout] 留出网络时间。`T=300` 时分别为 315、325、330 秒。每一步传递剩余预算，排队和重用连接均不重置截止时间。

[HTTP 中间件][middleware] 返回响应对象就释放请求许可，[DispatchClient][client] 只控制调用方等待。负责实际写数据的连接任务也必须执行截止时间。请求和响应从排队、编码到最后一批字节刷出，始终占用相应的字节额度；发送完、丢弃未发数据或销毁连接后才归还。

- **API 写 RPC 请求，Runner 写 RPC 响应。** 两端的 [RPC 连接任务][rpc-write]分别跟踪发送队列和写缓冲中最早的截止时间。请求受原机最晚接收时间约束，响应受 RPC 截止时间约束。即使连接一直不可写，数据还没交给编码器，计时也要生效。
- **RPC 帧超时。** 未开始写的帧可以丢弃并结束对应调用。已开始写帧却无法按时刷出时，关闭该执行连接，释放队列和缓冲。受影响且已派发但未收到完整结果的调用按结果未知处理，禁止重发。
- **API 写 HTTP。** [HTTP 连接任务][http-write] 对每次响应单独计时。即使客户端完全停读、框架不再拉取响应体，计时仍须生效。超时后关闭连接，不能在半份 JSON 后拼错误体；调用方将不完整的响应视为失败。发送完成撤销本次计时，不能误关复用该连接的下一次请求。

### 断开等待后，谁收尾

**Runner 按原时限结束等待。** 任务接管后，调用方断开不会重置 `T`。到期仍未收齐退出与输出时，Runner 报告命令超时，由 API 返回 408 `timeout`。有执行句柄且未确认退出时，沿用 [Runtime 的 kill][timeout]，最多等 1 秒。无人接收的结果直接丢弃。Runner 退出前只在关停宽限期内等待这些任务。

**guest 另有本地期限。** 设 Runner 开始处理到 guest 安装超时任务用了 `Δ` 秒。guest 从安装时起计 `T+5` 秒，届时对仍可核实的进程[尝试 TERM，宽限 2 秒后再尝试 KILL][guest-timeout]。相对 Runner 起点分别是 `Δ+T+5`、`Δ+T+7`。这是异常清理时间，不延长客户端等待，也不保证消除已发生的副作用。

**主进程退出，子进程仍持有管道。** [现有 guest][observer] 会取消进程超时任务，再等两路输出结束。[已有测试][pipe-test]表明，写端未关时记录仍为 `Live`，而[存活列表][live-list]已看不到主进程。同步执行必须有独立的输出截止时间，主进程退出不能取消它。

在 `T` 内等到的迟到输出照常收集。最晚到 guest 本地的 `T+5` 期限，即使 Runner 已退出，guest 也要停止并等待两路读取及转发任务结束，关闭管道，标记未完输出并[唤醒等待者][drain-wait]。单独中止读取任务不会自动产生 EOF。

**短命令也要等结果交接。** [`ExecStream` 先启动，再取得输出读取者][started]。即使主进程在这两步之间退出且两路都已结束，guest 也要保留结果，直至执行流取得退出状态和输出的所有权，或到期放弃。不能因观察到 EOF 就删除记录。

完成交接或到期放弃后，若主进程已退出，释放执行记录、缓冲和回收器中的登记。若退出未确认，保留最小进程跟踪和终止任务，不能提前调用会[一并取消超时任务的完整释放][release-state]。不按已退出主进程的旧 PID 杀子进程。该规则仅适用于本次同步调用，普通会话的重复等待语义保持不变。

**自动停止保护。** Runner 无法确认退出时，在释放活动守卫前，先把保护移交给该运行代次的恢复任务。请求与输出缓冲按各自生命周期释放。已知 ID 时只查原命令；启动回包丢失或 Runner 重启后，在允许自动停止前向 guest 核实本次运行。除枚举存活的非主命令外，guest 还须在同一份快照中报告是否仍有创建中或创建结果未知的任务。普通[存活列表][discovery]为空不足以解除保护。证据不足时跳过自动停止、记录告警，由后续核实或整盒停止清除保护。

这会在异常恢复时增加 guest 查询，持续无法核实时可能延长计费时间。当前原生 [Create 规格][spec] 返回 `auto_stop:0`、`auto_resume:false`，自动停止尚需单独验证。

### 每次执行花在哪里

图 2 的预算按已运行、按 ID、无幂等键、能力缓存已命中、不指定 `user`、余额视图就绪、连接可复用计算。下表是方案估算，未做性能测量。

| 位置 | 每条命令 | 额外成本 |
| --- | --- | --- |
| SDK 到 API | 已有句柄时 1 次 POST | `get()` 另需 1 次 Box GET；冷启动多 1 次配置 GET；指定 `user` 每条再多 1 次实时 GET |
| API 到 PG | 1 条主库查询，合并权限、归属、意图 | 前提是替换 exec 路由的认证步骤；照搬当前认证会多读凭据缓存，未命中还要查库和回填 |
| API 到 Redis | [宿主查询][host] 1 批 3 条 `HGETALL`，读取登记、快照、账本 | 心跳序号更新时可能再执行 1 次续期脚本；冷连接和客户端重试另计 |
| API 到 Runner | 1 次执行 RPC，回传全部结果 | 冷连接需 TCP 和双向 TLS；连接隔离会增加常驻套接字 |
| Runner 到 Runtime | 核对活动表；[进入生命周期锁][enter-operation]要[打开锁文件][lock-file]、[读 SQLite 状态并反序列化][state-read]。按 [`local_launch_info`][launch] 的方式[读 PID 文件并核实 shim][pid] | 同一 Box 的并发命令可能等锁。句柄失效或接回实例的数据库成本见下表 |
| Runtime 到 guest | 已建连时发起 `ExecStream`、关闭 stdin、收取退出和输出。容器运行状态随 zygote 创建请求核实 | 专用连接首次建立时多一次 socket 连接与一次 `Ping`；异常时可能按原 ID 查询、终止或核实待创建任务 |

**本地 SQLite 成本。** [引擎缓存][engine]保存弱引用。一次命令结束后，如果没有其他强引用，下一条命令仍可能要重新接回 VM。以下按精确 ID、无并发重试估算，只统计句柄查找、锁内状态刷新和接回实例的 SQL 语句。

| 场景 | [取配置和状态][db-load] | 锁内刷新 | [接回时再读][adopt-read]并[写回状态][adopt-write] | 合计 |
| --- | --- | --- | --- | --- |
| 句柄命中，`LiveState` 已就绪 | 0 | 1 读 | 0 | 1 读 |
| 句柄命中，需接回运行中的 VM | 0 | 1 读 | 1 读、1 写 | 2 读、1 写 |
| 句柄未命中，需接回运行中的 VM | 2 读 | 1 读 | 1 读、1 写 | 4 读、1 写 |
| 精确 ID 不存在 | 2 读 | 0 | 0 | 2 读，拒绝 |

接回时的写入是实际的 [`UPDATE`][db-write]。现有通用查找在 ID 缺失时还可能[遍历本机全部配置与状态][db-scan]，执行入口不得退回名称或前缀查找。验收时单独统计句柄命中率、锁等待和重新接回的频率。

按名称访问时，同一主库查询还要查名称索引；创建时多维护该索引。带键首次请求另需 1 次 Redis 登记、每秒 1 次心跳、1 次结果更新；命中回放只做 1 次重放查询，免去宿主查找和执行 RPC。异常清理和迟到结果补写各需一次有持有者校验的更新。序列化响应最多 1 MiB，键、状态、指纹等存储另计，需按带键流量单独估算 24 小时容量。

举例：假设 100 万个 Box 每秒有 1% 各执行一次，即 10,000 次/秒。API 每秒有 10,000 次 PG 查询、30,000 条 Redis 读命令。各 Runner 上述 SQLite 操作合计，全部命中已就绪句柄时每秒 10,000 读；全部重新取句柄并接回时每秒 40,000 读、10,000 写。实际磁盘流量取决于缓存和写入方式。忽略转义和协议开销，每次平均返回 4 KiB 时，API 接收和发送结果各约 39 MiB/s；平均 1 MiB 时各约 9.77 GiB/s。

同样的请求量下，平均等待 100 毫秒约有 1,000 个请求同时在途，等待 10 秒则约有 100,000 个。**决定是否拆入口的是调用频率、输出分布和并发等待时间，单看 Box 总数无法判断。**

后续先复用按 `runner_id` 索引、未过期且身份完整的本地宿主目录，减少 Redis 读。调度候选会过滤容量等条件，不能直接当作已有 Box 的访问目录。短命令只用 1 轮 Redis、0 次 PG 仍是优化目标；在能证明撤权后旧回填、缓存缺失和切主都不会恢复旧授权前，保留 PG 核验。

## 落地顺序和验收

1. **guest、Runtime 与 Runner。** 先落实 guest 的创建和输出清理责任，再加入限定运行代次的入口和活动保护，验证启动、退出、超时及停止竞态；通过原生 `Session` 接通独立执行消息。
2. **API。** 打通授权、名称解析、带键重放、超时、限额和错误映射。用同一批旧 SDK 和原始 HTTP 请求分别调用两套服务，比较结果、请求头、错误码与命令实际启动次数。
3. **兼容验收。** 确认名称索引、重放存储、凭据来源和目标 Runner 能力满足契约后再开放。只接同步流量；异步、attach 和离线取结果不在首版。不得以修改 SDK 默认值来通过验收。

| 要验证的风险 | 验收方法和期望结果 |
| --- | --- |
| 走到了原型或绕过 API | 用真实 SDK、原生 HTTPS、私网 mTLS、`next::Runner` 与真实 VM 执行一次带唯一标记的命令，核对只有一次启动和零次升级 |
| 同步公开接口不兼容 | 匿名 GET 配置；旧版 Python、Node、Rust 从获取 Box 到显式同步；分别试无前缀、`default`、组织前缀、ID、点号名称、重名和已停 Box。另测直接按名称 POST |
| Box GET 的默认值差异 | 断言 GET 明确返回实际 `auto_stop`，包括 0。两版 SDK 从同一响应解码出与 Runner 空闲停止策略一致的数值，再发同步 POST |
| 旧 SDK 解码出不同的错误 | 逐项注入[旧同步错误用例][error-tests]中的失败，比较 HTTP 状态、错误体、响应头和 SDK 错误类型。客户端断开后不再写错误体 |
| 请求被重发 | 验证入口不向旧 SDK 返回 307/308；模拟上游跳转和派发后断连，代理与 API 均不得重新发送命令 |
| 同键重复执行或串读 | 跨 API 并发、换序 JSON、名称换 ID、输入改变但目标不存在、404 后创建同名 Box、`retryable` 和 `complete` 下名称复用、撤权，核对状态码和实际启动次数 |
| 登记顺序与状态 | 组合非法 JSON 和失效凭据；分别在登记前、登记后唤醒前、可能已唤醒后拒绝余额检查。对应未登记、`retryable`、`unknown`。模拟不同连接上的清理早于登记、[登记迟到][release-test]和持有者变化，不得误清或放行第二次启动 |
| 重放记录丢失或被覆盖 | 测试断连后迟到成功、切主、首次登记后 24 小时、783,360 字节上下边界。记录有效且未回退时最多启动一次 |
| SDK 语义变化 | 覆盖 `pwd`、环境覆盖、指定用户、stdin EOF、非零退出、信号、无效 UTF-8、双路截断和子进程延迟关管道；默认调用拒绝时标记文件不存在 |
| 旧凭据与错误实例 | 删除意图刚提交、原机尚未收到 Destroy，模拟 Redis 旧值回填与切主；再测撤销密钥、普通密钥跨组织、进程或运行代次变更，均不得启动 |
| 系统管理员 | 用无目标组织成员记录的管理员密钥及 JWT 对照旧入口；撤销角色后不能继续跨组织 |
| 环境变量改变执行位置 | `BOXLITE_EXECUTOR` 分别测省略、空串、`guest`、本容器、其他容器和未知值。均按省略执行，检查容器标记和进程可见的默认值。其他变量正常生效；同键改值仍属于不同输入 |
| 连接跨越 Stop/Start | 第 7 次运行验证后暂停投递，断开底层连接，Stop/Start 复用 socket 路径后恢复投递。第 8 次运行启动数为零，旧查询和终止请求也不得落入新实例。旧 guest 不支持同步清理时禁止降级启动 |
| VM 先于容器就绪 | 延迟后台启动，覆盖有端口和自定义主命令的 Box。主命令最多启动一次，用户命令只在容器就绪后提交一次。再测状态不可读、主进程已退出、创建后句柄失败，均不得重试创建 |
| 并发、取消和重启 | 让取消分别先于、晚于执行任务接管。前者零启动，后者等待结束但命令仍受原时限约束。静默命令不会被自动停止，手动停止不等待命令超时，重启不重放 |
| guest 创建时断链 | 分别在 zygote 创建中、创建成功尚未登记、登记后尚未安装超时任务时终止 Runner。确认 guest 收尾，空存活列表不能解除创建保护。再测创建回包丢失，结果未知且不重发 |
| 同为 `Failed` 的两种故障 | 重复使用不存在的工作目录，确认用户程序零启动，回收后名额归还。另在子进程已创建后让启动报告读取失败，确认不会重发，未确认退出前持续跟踪 |
| 排队超过命令时限 | `T=0.1` 秒，分别阻塞容器锁和 zygote 通信锁，待 guest 创建期限过后放行，用户命令启动数为零 |
| 输出与退出不同步 | 让短命令在读取者接入前退出，结果仍完整。主进程退出后，延迟写完的输出应收齐；始终不关时返回 408。重复执行并模拟 Runner 退出，确认 guest 的 `Live` 记录、等待任务、管道和缓冲不会累积 |
| 传输边界 | 覆盖 0.1、30、300 秒及越界值；每路 1,024、1,048,576、10,485,760 字节，双路合计超过 8 MiB、极端转义及慢读，核对响应和预算释放 |
| 对端保持连接但完全停读 | 分别阻塞 RPC 请求、RPC 响应与 HTTP 响应，覆盖排队未编码及已写半帧。检查到期丢弃或断连、字节额度归还、同连接受影响的命令不重发；正常复用时前一响应的计时不影响后一响应 |
| 实例查找成本 | 逐项核对 SQLite 表中的读写次数。精确 ID 缺失而另有同名实例时，不能执行、不能扫描全部配置 |
| 混合负载 | 同一宿主、镜像和命令分布，分开测冷暖连接、短命令、长静默及大输出。记录吞吐、P50/P99、PG 和 Redis 次数、SQLite 读写次数、锁等待、排队、内存峰值及 Create/Stop P99 |

上表列出验收目标。[跨服务测试](../../../src/apps/tests/tests/box_lifecycle/exec.rs)覆盖授权、重放和慢读；[真实 VM 示例](../../../src/apps/tests/examples/vm_exec.rs)通过 HTTPS 和私网 mTLS 验证命令只执行一次，并在 Stop/Start 后检查持久盘。示例使用测试身份和本地 Runtime 适配器。Linux 原生 VMM 的验证入口为 `make cp-runner-kvm`。生产身份、存储切主和混合负载仍需单独验证。

[old]: https://github.com/boxlite-ai/boxlite/tree/9aef9cdfbccf937887e148b88a5eabd90736eec9
[new]: https://github.com/boxlite-ai/boxlite/tree/0037a3462bc1832e7fde476264063eb18c379e34/src/apps
[py]: https://github.com/boxlite-ai/boxlite/blob/9aef9cdfbccf937887e148b88a5eabd90736eec9/sdks/python/boxlite/simplebox.py#L338-L420
[node]: https://github.com/boxlite-ai/boxlite/blob/9aef9cdfbccf937887e148b88a5eabd90736eec9/sdks/node/lib/simplebox.ts#L920-L982
[rest]: https://github.com/boxlite-ai/boxlite/blob/9aef9cdfbccf937887e148b88a5eabd90736eec9/src/boxlite/src/rest/litebox.rs#L376-L457
[sdk-get]: https://github.com/boxlite-ai/boxlite/blob/9aef9cdfbccf937887e148b88a5eabd90736eec9/src/boxlite/src/rest/runtime.rs#L617-L628
[get-route]: https://github.com/boxlite-ai/boxlite/blob/0037a3462bc1832e7fde476264063eb18c379e34/src/apps/api/src/http.rs#L22-L82
[get-body]: https://github.com/boxlite-ai/boxlite/blob/0037a3462bc1832e7fde476264063eb18c379e34/src/apps/api/src/app/boxes.rs#L382-L391
[idle-old]: https://github.com/boxlite-ai/boxlite/blob/9aef9cdfbccf937887e148b88a5eabd90736eec9/src/boxlite/src/rest/types.rs#L515-L525
[idle-new]: https://github.com/boxlite-ai/boxlite/blob/0037a3462bc1832e7fde476264063eb18c379e34/src/boxlite/src/rest/types.rs#L490-L569
[proxy]: https://github.com/boxlite-ai/boxlite/blob/9aef9cdfbccf937887e148b88a5eabd90736eec9/apps/api/src/boxlite-rest/boxlite-proxy.controller.ts#L1201-L1348
[ws]: https://github.com/boxlite-ai/boxlite/blob/9aef9cdfbccf937887e148b88a5eabd90736eec9/apps/api/src/boxlite-rest/boxlite-ws-proxy.service.ts#L527-L691
[go-controller]: https://github.com/boxlite-ai/boxlite/blob/9aef9cdfbccf937887e148b88a5eabd90736eec9/apps/runner/pkg/api/controllers/boxlite_exec.go#L150-L283
[go-sdk]: https://github.com/boxlite-ai/boxlite/blob/9aef9cdfbccf937887e148b88a5eabd90736eec9/sdks/go/exec.go#L655-L675
[ffi]: https://github.com/boxlite-ai/boxlite/blob/9aef9cdfbccf937887e148b88a5eabd90736eec9/sdks/c/src/exec/sync.rs#L159-L202
[manager]: https://github.com/boxlite-ai/boxlite/blob/9aef9cdfbccf937887e148b88a5eabd90736eec9/apps/runner/pkg/boxlite/exec_manager.go#L421-L566
[go-attach]: https://github.com/boxlite-ai/boxlite/blob/9aef9cdfbccf937887e148b88a5eabd90736eec9/apps/runner/pkg/api/controllers/boxlite_exec_attach.go#L234-L323
[replay]: https://github.com/boxlite-ai/boxlite/blob/9aef9cdfbccf937887e148b88a5eabd90736eec9/apps/api/src/boxlite-rest/request-replay.interceptor.ts#L47-L104
[billing-guard]: https://github.com/boxlite-ai/boxlite/blob/9aef9cdfbccf937887e148b88a5eabd90736eec9/apps/api/src/boxlite-rest/boxlite-proxy.controller.ts#L571-L586
[parse-order]: https://github.com/boxlite-ai/boxlite/blob/9aef9cdfbccf937887e148b88a5eabd90736eec9/apps/api/src/main.ts#L90-L148
[last-balance]: https://github.com/boxlite-ai/boxlite/blob/9aef9cdfbccf937887e148b88a5eabd90736eec9/apps/api/src/boxlite-rest/boxlite-proxy.controller.ts#L1117-L1125
[no-effect]: https://github.com/boxlite-ai/boxlite/blob/9aef9cdfbccf937887e148b88a5eabd90736eec9/apps/api/src/boxlite-rest/boxlite-proxy.controller.ts#L1213-L1289
[replay-error]: https://github.com/boxlite-ai/boxlite/blob/9aef9cdfbccf937887e148b88a5eabd90736eec9/apps/api/src/boxlite-rest/request-replay.interceptor.ts#L149-L163
[valkey-write]: https://github.com/boxlite-ai/boxlite/blob/0037a3462bc1832e7fde476264063eb18c379e34/src/apps/crates/clients/valkey/src/pool.rs#L78-L121
[release-claim]: https://github.com/boxlite-ai/boxlite/blob/9aef9cdfbccf937887e148b88a5eabd90736eec9/apps/api/src/boxlite-rest/box-request-replay.service.ts#L268-L300
[release-test]: https://github.com/boxlite-ai/boxlite/blob/9aef9cdfbccf937887e148b88a5eabd90736eec9/apps/api/src/boxlite-rest/box-request-replay.service.spec.ts#L213-L243
[replay-store]: https://github.com/boxlite-ai/boxlite/blob/9aef9cdfbccf937887e148b88a5eabd90736eec9/apps/api/src/boxlite-rest/box-request-replay.service.ts#L10-L66
[openapi]: https://github.com/boxlite-ai/boxlite/blob/9aef9cdfbccf937887e148b88a5eabd90736eec9/openapi/box.openapi.yaml#L4860-L4948
[operation]: https://github.com/boxlite-ai/boxlite/blob/9aef9cdfbccf937887e148b88a5eabd90736eec9/openapi/box.openapi.yaml#L1025-L1110
[config]: https://github.com/boxlite-ai/boxlite/blob/9aef9cdfbccf937887e148b88a5eabd90736eec9/openapi/box.openapi.yaml#L180-L196
[auth]: https://github.com/boxlite-ai/boxlite/blob/9aef9cdfbccf937887e148b88a5eabd90736eec9/openapi/box.openapi.yaml#L67-L82
[key-role]: https://github.com/boxlite-ai/boxlite/blob/9aef9cdfbccf937887e148b88a5eabd90736eec9/apps/api/src/auth/api-key.strategy.ts#L174-L193
[jwt-role]: https://github.com/boxlite-ai/boxlite/blob/9aef9cdfbccf937887e148b88a5eabd90736eec9/apps/api/src/auth/jwt.strategy.ts#L152-L163
[org-header]: https://github.com/boxlite-ai/boxlite/blob/9aef9cdfbccf937887e148b88a5eabd90736eec9/apps/api/src/common/constants/header.constants.ts#L17-L24
[org-guard]: https://github.com/boxlite-ai/boxlite/blob/9aef9cdfbccf937887e148b88a5eabd90736eec9/apps/api/src/organization/guards/organization-access.guard.ts#L47-L99
[permission-guard]: https://github.com/boxlite-ai/boxlite/blob/9aef9cdfbccf937887e148b88a5eabd90736eec9/apps/api/src/organization/guards/organization-resource-action.guard.ts#L62-L94
[prefix]: https://github.com/boxlite-ai/boxlite/blob/9aef9cdfbccf937887e148b88a5eabd90736eec9/apps/api/src/organization/guards/organization-access.guard.ts#L124-L134
[parser]: https://github.com/boxlite-ai/boxlite/blob/9aef9cdfbccf937887e148b88a5eabd90736eec9/apps/api/src/mcp/mcp-body.ts#L19-L57
[lookup]: https://github.com/boxlite-ai/boxlite/blob/9aef9cdfbccf937887e148b88a5eabd90736eec9/apps/api/src/box/services/box.service.ts#L1388-L1435
[schema]: https://github.com/boxlite-ai/boxlite/blob/0037a3462bc1832e7fde476264063eb18c379e34/src/apps/migrations/0001_control_plane.sql#L1-L24
[resume]: https://github.com/boxlite-ai/boxlite/blob/9aef9cdfbccf937887e148b88a5eabd90736eec9/apps/api/src/boxlite-rest/boxlite-proxy.controller.ts#L110-L127
[readiness]: https://github.com/boxlite-ai/boxlite/blob/9aef9cdfbccf937887e148b88a5eabd90736eec9/apps/api/src/box/errors/box-readiness.error.ts#L10-L59
[error-shape]: https://github.com/boxlite-ai/boxlite/blob/9aef9cdfbccf937887e148b88a5eabd90736eec9/openapi/box.openapi.yaml#L3780-L3804
[error-codes]: https://github.com/boxlite-ai/boxlite/blob/9aef9cdfbccf937887e148b88a5eabd90736eec9/apps/api/src/exceptions/dependency-outage.exception.ts#L9-L69
[flatten]: https://github.com/boxlite-ai/boxlite/blob/9aef9cdfbccf937887e148b88a5eabd90736eec9/apps/api/src/boxlite-rest/boxlite-proxy.controller.ts#L173-L211
[api-errors]: https://github.com/boxlite-ai/boxlite/blob/9aef9cdfbccf937887e148b88a5eabd90736eec9/apps/api/src/filters/all-exceptions.filter.ts#L119-L159
[classify]: https://github.com/boxlite-ai/boxlite/blob/9aef9cdfbccf937887e148b88a5eabd90736eec9/apps/runner/pkg/api/controllers/boxlite_exec.go#L484-L528
[sdk-map]: https://github.com/boxlite-ai/boxlite/blob/9aef9cdfbccf937887e148b88a5eabd90736eec9/apps/runner/pkg/api/controllers/sdk_errors.go#L12-L52
[refusal]: https://github.com/boxlite-ai/boxlite/blob/9aef9cdfbccf937887e148b88a5eabd90736eec9/docs/reference/errors.md#L299-L312
[sdk-errors]: https://github.com/boxlite-ai/boxlite/blob/9aef9cdfbccf937887e148b88a5eabd90736eec9/src/boxlite/src/rest/error.rs#L45-L99
[error-tests]: https://github.com/boxlite-ai/boxlite/blob/9aef9cdfbccf937887e148b88a5eabd90736eec9/apps/runner/pkg/api/controllers/boxlite_exec_test.go#L781-L938
[key-spec]: https://github.com/boxlite-ai/boxlite/blob/9aef9cdfbccf937887e148b88a5eabd90736eec9/openapi/box.openapi.yaml#L2959-L2977
[discovery-test]: https://github.com/boxlite-ai/boxlite/blob/9aef9cdfbccf937887e148b88a5eabd90736eec9/apps/api/src/boxlite-rest/request-replay-discovery.integration.spec.ts#L98-L138
[fingerprint]: https://github.com/boxlite-ai/boxlite/blob/9aef9cdfbccf937887e148b88a5eabd90736eec9/apps/api/src/boxlite-rest/request-replay-policy.ts#L62-L89
[create-hash]: https://github.com/boxlite-ai/boxlite/blob/0037a3462bc1832e7fde476264063eb18c379e34/src/apps/api/src/http/replay.rs#L23-L86
[capture]: https://github.com/boxlite-ai/boxlite/blob/9aef9cdfbccf937887e148b88a5eabd90736eec9/apps/api/src/boxlite-rest/request-replay-response.ts#L22-L99
[ownership]: https://github.com/boxlite-ai/boxlite/blob/9aef9cdfbccf937887e148b88a5eabd90736eec9/apps/api/src/boxlite-rest/box-request-replay.service.ts#L74-L145
[http]: https://github.com/boxlite-ai/boxlite/blob/0037a3462bc1832e7fde476264063eb18c379e34/src/apps/api/src/http.rs#L65-L147
[boxes]: https://github.com/boxlite-ai/boxlite/blob/0037a3462bc1832e7fde476264063eb18c379e34/src/apps/api/src/app/boxes.rs#L476-L523
[backend]: https://github.com/boxlite-ai/boxlite/blob/0037a3462bc1832e7fde476264063eb18c379e34/src/apps/api/src/lib.rs#L67-L142
[main]: https://github.com/boxlite-ai/boxlite/blob/0037a3462bc1832e7fde476264063eb18c379e34/src/apps/runner/src/main.rs#L89-L166
[listener]: https://github.com/boxlite-ai/boxlite/blob/0037a3462bc1832e7fde476264063eb18c379e34/src/apps/runner/src/next/rpc.rs#L70-L90
[pin]: https://github.com/boxlite-ai/boxlite/blob/0037a3462bc1832e7fde476264063eb18c379e34/src/apps/api/src/app/boxes.rs#L371-L381
[dispatch]: https://github.com/boxlite-ai/boxlite/blob/0037a3462bc1832e7fde476264063eb18c379e34/src/apps/crates/contracts/src/dispatch.rs#L629-L679
[runtime]: https://github.com/boxlite-ai/boxlite/blob/0037a3462bc1832e7fde476264063eb18c379e34/src/apps/runner/src/next/runtime.rs#L39-L68
[runtime-error]: https://github.com/boxlite-ai/boxlite/blob/0037a3462bc1832e7fde476264063eb18c379e34/src/apps/runner/src/next/runtime.rs#L69-L80
[local-get]: https://github.com/boxlite-ai/boxlite/blob/0037a3462bc1832e7fde476264063eb18c379e34/src/apps/runner/src/next/runtime.rs#L286-L310
[exact-id]: https://github.com/boxlite-ai/boxlite/blob/0037a3462bc1832e7fde476264063eb18c379e34/src/boxlite/src/litebox/manager.rs#L120-L156
[report-running]: https://github.com/boxlite-ai/boxlite/blob/0037a3462bc1832e7fde476264063eb18c379e34/src/apps/runner/src/next/runtime.rs#L561-L594
[proto-test]: https://github.com/boxlite-ai/boxlite/blob/0037a3462bc1832e7fde476264063eb18c379e34/src/apps/tests/tests/sdk_runner_flow.rs#L134-L150
[native-test]: https://github.com/boxlite-ai/boxlite/blob/0037a3462bc1832e7fde476264063eb18c379e34/src/apps/runner/src/next/tests/api.rs#L8-L36
[accounts]: https://github.com/boxlite-ai/boxlite/blob/0037a3462bc1832e7fde476264063eb18c379e34/src/apps/api/src/store/accounts.rs#L75-L120
[owner]: https://github.com/boxlite-ai/boxlite/blob/0037a3462bc1832e7fde476264063eb18c379e34/src/apps/api/src/store/lifecycle.rs#L118-L175
[balance]: https://github.com/boxlite-ai/boxlite/blob/0037a3462bc1832e7fde476264063eb18c379e34/src/apps/api/src/store/quota.rs#L119-L137
[route-host]: https://github.com/boxlite-ai/boxlite/blob/0037a3462bc1832e7fde476264063eb18c379e34/src/apps/api/src/store/runner.rs#L74-L89
[host]: https://github.com/boxlite-ai/boxlite/blob/0037a3462bc1832e7fde476264063eb18c379e34/src/apps/api/src/store/runner.rs#L178-L267
[links]: https://github.com/boxlite-ai/boxlite/blob/0037a3462bc1832e7fde476264063eb18c379e34/src/apps/api/src/app/boxes/links.rs#L18-L47
[middleware]: https://github.com/boxlite-ai/boxlite/blob/0037a3462bc1832e7fde476264063eb18c379e34/src/apps/api/src/middleware/mod.rs#L44-L103
[ttl]: https://github.com/boxlite-ai/boxlite/blob/0037a3462bc1832e7fde476264063eb18c379e34/src/apps/crates/contracts/src/redis/mod.rs#L79-L87
[activity]: https://github.com/boxlite-ai/boxlite/blob/0037a3462bc1832e7fde476264063eb18c379e34/src/apps/runner/src/next/heartbeat.rs#L43-L178
[rpc-cancel]: https://github.com/boxlite-ai/boxlite/blob/0037a3462bc1832e7fde476264063eb18c379e34/src/apps/crates/contracts/src/dispatch/frame.rs#L64-L102
[observations]: https://github.com/boxlite-ai/boxlite/blob/0037a3462bc1832e7fde476264063eb18c379e34/src/apps/runner/src/next/store/queries.rs#L235-L276
[scheduler]: https://github.com/boxlite-ai/boxlite/blob/0037a3462bc1832e7fde476264063eb18c379e34/src/apps/runner/src/next/scheduler.rs#L188-L259
[live]: https://github.com/boxlite-ai/boxlite/blob/0037a3462bc1832e7fde476264063eb18c379e34/src/boxlite/src/litebox/box_impl.rs#L886-L910
[socket]: https://github.com/boxlite-ai/boxlite/blob/0037a3462bc1832e7fde476264063eb18c379e34/src/boxlite/src/litebox/config.rs#L50-L68
[channel]: https://github.com/boxlite-ai/boxlite/blob/0037a3462bc1832e7fde476264063eb18c379e34/src/boxlite/src/portal/connection.rs#L39-L110
[guest-info]: https://github.com/boxlite-ai/boxlite/blob/0037a3462bc1832e7fde476264063eb18c379e34/src/boxlite/src/portal/interfaces/guest.rs#L106-L136
[fallback]: https://github.com/boxlite-ai/boxlite/blob/0037a3462bc1832e7fde476264063eb18c379e34/src/boxlite/src/portal/interfaces/exec.rs#L204-L234
[impl]: https://github.com/boxlite-ai/boxlite/blob/0037a3462bc1832e7fde476264063eb18c379e34/src/boxlite/src/litebox/box_impl.rs#L631-L698
[boot]: https://github.com/boxlite-ai/boxlite/blob/0037a3462bc1832e7fde476264063eb18c379e34/src/boxlite/src/litebox/box_impl.rs#L1452-L1464
[background-start]: https://github.com/boxlite-ai/boxlite/blob/0037a3462bc1832e7fde476264063eb18c379e34/src/boxlite/src/litebox/box_impl.rs#L469-L544
[launch-mark]: https://github.com/boxlite-ai/boxlite/blob/0037a3462bc1832e7fde476264063eb18c379e34/src/boxlite/src/litebox/state.rs#L433-L441
[start-epoch]: https://github.com/boxlite-ai/boxlite/blob/0037a3462bc1832e7fde476264063eb18c379e34/src/boxlite/src/litebox/mod.rs#L138-L152
[adopt-start]: https://github.com/boxlite-ai/boxlite/blob/0037a3462bc1832e7fde476264063eb18c379e34/src/boxlite/src/litebox/box_impl.rs#L1871-L1878
[container-state]: https://github.com/boxlite-ai/boxlite/blob/0037a3462bc1832e7fde476264063eb18c379e34/src/guest/src/container/runner/mod.rs#L168-L213
[container-check]: https://github.com/boxlite-ai/boxlite/blob/0037a3462bc1832e7fde476264063eb18c379e34/src/guest/src/container/lifecycle.rs#L223-L242
[tenant]: https://github.com/boxlite-ai/boxlite/blob/0037a3462bc1832e7fde476264063eb18c379e34/src/guest/src/container/runner/tenant.rs#L14-L45
[handle-error]: https://github.com/boxlite-ai/boxlite/blob/0037a3462bc1832e7fde476264063eb18c379e34/src/guest/src/container/command.rs#L285-L299
[revive]: https://github.com/boxlite-ai/boxlite/blob/0037a3462bc1832e7fde476264063eb18c379e34/src/guest/src/service/exec/mod.rs#L852-L879
[launch]: https://github.com/boxlite-ai/boxlite/blob/0037a3462bc1832e7fde476264063eb18c379e34/src/boxlite/src/litebox/mod.rs#L124-L136
[enter-operation]: https://github.com/boxlite-ai/boxlite/blob/0037a3462bc1832e7fde476264063eb18c379e34/src/boxlite/src/litebox/box_impl/operations.rs#L45-L82
[lock-file]: https://github.com/boxlite-ai/boxlite/blob/0037a3462bc1832e7fde476264063eb18c379e34/src/boxlite/src/lock/file.rs#L159-L184
[state-read]: https://github.com/boxlite-ai/boxlite/blob/0037a3462bc1832e7fde476264063eb18c379e34/src/boxlite/src/db/boxes.rs#L127-L151
[db-load]: https://github.com/boxlite-ai/boxlite/blob/0037a3462bc1832e7fde476264063eb18c379e34/src/boxlite/src/db/boxes.rs#L315-L325
[adopt-read]: https://github.com/boxlite-ai/boxlite/blob/0037a3462bc1832e7fde476264063eb18c379e34/src/boxlite/src/litebox/box_impl.rs#L1690-L1728
[adopt-write]: https://github.com/boxlite-ai/boxlite/blob/0037a3462bc1832e7fde476264063eb18c379e34/src/boxlite/src/litebox/box_impl.rs#L1810-L1819
[db-write]: https://github.com/boxlite-ai/boxlite/blob/0037a3462bc1832e7fde476264063eb18c379e34/src/boxlite/src/db/boxes.rs#L202-L225
[db-scan]: https://github.com/boxlite-ai/boxlite/blob/0037a3462bc1832e7fde476264063eb18c379e34/src/boxlite/src/db/boxes.rs#L346-L375
[pid]: https://github.com/boxlite-ai/boxlite/blob/0037a3462bc1832e7fde476264063eb18c379e34/src/boxlite/src/util/pid_file.rs#L215-L244
[sync]: https://github.com/boxlite-ai/boxlite/blob/0037a3462bc1832e7fde476264063eb18c379e34/src/boxlite/src/litebox/exec.rs#L461-L524
[guest-id]: https://github.com/boxlite-ai/boxlite/blob/0037a3462bc1832e7fde476264063eb18c379e34/src/guest/src/service/exec/mod.rs#L435-L514
[zygote]: https://github.com/boxlite-ai/boxlite/blob/0037a3462bc1832e7fde476264063eb18c379e34/src/guest/src/container/command.rs#L392-L409
[ipc]: https://github.com/boxlite-ai/boxlite/blob/0037a3462bc1832e7fde476264063eb18c379e34/src/guest/src/container/zygote.rs#L115-L132
[ipc-reply]: https://github.com/boxlite-ai/boxlite/blob/0037a3462bc1832e7fde476264063eb18c379e34/src/guest/src/container/zygote.rs#L224-L266
[build-result]: https://github.com/boxlite-ai/boxlite/blob/0037a3462bc1832e7fde476264063eb18c379e34/src/guest/src/container/zygote.rs#L41-L53
[build-error]: https://github.com/boxlite-ai/boxlite/blob/0037a3462bc1832e7fde476264063eb18c379e34/src/guest/src/container/runner/mod.rs#L73-L93
[workdir-failure]: https://github.com/boxlite-ai/boxlite/blob/0037a3462bc1832e7fde476264063eb18c379e34/src/guest/src/container/runner/tenant.rs#L46-L70
[report-failure]: https://github.com/boxlite-ai/boxlite/blob/0037a3462bc1832e7fde476264063eb18c379e34/src/guest/src/container/runner/tenant.rs#L91-L109
[reservation]: https://github.com/boxlite-ai/boxlite/blob/0037a3462bc1832e7fde476264063eb18c379e34/src/guest/src/service/exec/registry.rs#L32-L62
[publish]: https://github.com/boxlite-ai/boxlite/blob/0037a3462bc1832e7fde476264063eb18c379e34/src/guest/src/service/exec/mod.rs#L520-L594
[rejected]: https://github.com/boxlite-ai/boxlite/blob/0037a3462bc1832e7fde476264063eb18c379e34/src/guest/src/service/exec/state.rs#L114-L137
[observer]: https://github.com/boxlite-ai/boxlite/blob/0037a3462bc1832e7fde476264063eb18c379e34/src/guest/src/service/exec/registry.rs#L561-L601
[pipe-test]: https://github.com/boxlite-ai/boxlite/blob/0037a3462bc1832e7fde476264063eb18c379e34/src/guest/src/service/exec/registry.rs#L952-L988
[live-list]: https://github.com/boxlite-ai/boxlite/blob/0037a3462bc1832e7fde476264063eb18c379e34/src/guest/src/service/exec/state.rs#L144-L149
[drain-wait]: https://github.com/boxlite-ai/boxlite/blob/0037a3462bc1832e7fde476264063eb18c379e34/src/guest/src/service/exec/output.rs#L266-L330
[release-state]: https://github.com/boxlite-ai/boxlite/blob/0037a3462bc1832e7fde476264063eb18c379e34/src/guest/src/service/exec/state.rs#L520-L566
[started]: https://github.com/boxlite-ai/boxlite/blob/0037a3462bc1832e7fde476264063eb18c379e34/src/guest/src/service/exec/mod.rs#L220-L239
[guest]: https://github.com/boxlite-ai/boxlite/blob/0037a3462bc1832e7fde476264063eb18c379e34/src/guest/src/service/exec/mod.rs#L355-L409
[portal]: https://github.com/boxlite-ai/boxlite/blob/0037a3462bc1832e7fde476264063eb18c379e34/src/boxlite/src/portal/interfaces/exec.rs#L109-L192
[stream-error]: https://github.com/boxlite-ai/boxlite/blob/0037a3462bc1832e7fde476264063eb18c379e34/src/boxlite/src/portal/interfaces/exec.rs#L531-L577
[shutdown]: https://github.com/boxlite-ai/boxlite/blob/0037a3462bc1832e7fde476264063eb18c379e34/src/boxlite/src/portal/interfaces/exec.rs#L803-L836
[executor]: https://github.com/boxlite-ai/boxlite/blob/9aef9cdfbccf937887e148b88a5eabd90736eec9/src/guest/src/service/exec/mod.rs#L689-L847
[selector-error]: https://github.com/boxlite-ai/boxlite/blob/9aef9cdfbccf937887e148b88a5eabd90736eec9/src/guest/src/service/exec/mod.rs#L661-L671
[selector-map]: https://github.com/boxlite-ai/boxlite/blob/9aef9cdfbccf937887e148b88a5eabd90736eec9/src/boxlite/src/portal/interfaces/exec.rs#L1161-L1169
[default-env]: https://github.com/boxlite-ai/boxlite/blob/9aef9cdfbccf937887e148b88a5eabd90736eec9/src/boxlite/src/litebox/box_impl.rs#L640-L661
[env-pass]: https://github.com/boxlite-ai/boxlite/blob/9aef9cdfbccf937887e148b88a5eabd90736eec9/src/guest/src/service/exec/executor.rs#L63-L88
[discovery]: https://github.com/boxlite-ai/boxlite/blob/0037a3462bc1832e7fde476264063eb18c379e34/src/boxlite/src/litebox/exec.rs#L252-L264
[limits]: https://github.com/boxlite-ai/boxlite/blob/0037a3462bc1832e7fde476264063eb18c379e34/src/apps/api/src/lib.rs#L22-L42
[rpc]: https://github.com/boxlite-ai/boxlite/blob/0037a3462bc1832e7fde476264063eb18c379e34/src/apps/crates/rpc/src/lib.rs#L14-L40
[codec]: https://github.com/boxlite-ai/boxlite/blob/0037a3462bc1832e7fde476264063eb18c379e34/src/apps/crates/rpc/src/transport.rs#L10-L74
[pool-key]: https://github.com/boxlite-ai/boxlite/blob/0037a3462bc1832e7fde476264063eb18c379e34/src/apps/api/src/runner/client.rs#L67-L85
[http-write]: https://github.com/boxlite-ai/boxlite/blob/0037a3462bc1832e7fde476264063eb18c379e34/src/apps/api/src/http/server.rs#L210-L231
[rpc-write]: https://github.com/boxlite-ai/boxlite/blob/0037a3462bc1832e7fde476264063eb18c379e34/src/apps/crates/rpc/src/server.rs#L116-L133
[sdk-timeout]: https://github.com/boxlite-ai/boxlite/blob/9aef9cdfbccf937887e148b88a5eabd90736eec9/src/boxlite/src/rest/litebox.rs#L376-L397
[post]: https://github.com/boxlite-ai/boxlite/blob/9aef9cdfbccf937887e148b88a5eabd90736eec9/src/boxlite/src/rest/client.rs#L463-L484
[sdk-policy]: https://github.com/boxlite-ai/boxlite/blob/9aef9cdfbccf937887e148b88a5eabd90736eec9/src/boxlite/src/rest/client.rs#L169-L188
[client]: https://github.com/boxlite-ai/boxlite/blob/0037a3462bc1832e7fde476264063eb18c379e34/src/apps/crates/rpc/src/dispatch.rs#L101-L127
[timeout]: https://github.com/boxlite-ai/boxlite/blob/0037a3462bc1832e7fde476264063eb18c379e34/src/boxlite/src/litebox/box_impl.rs#L2101-L2125
[guest-timeout]: https://github.com/boxlite-ai/boxlite/blob/0037a3462bc1832e7fde476264063eb18c379e34/src/guest/src/service/exec/timeout.rs#L43-L87
[spec]: https://github.com/boxlite-ai/boxlite/blob/0037a3462bc1832e7fde476264063eb18c379e34/src/apps/api/src/app/spec.rs#L73-L96
[engine]: https://github.com/boxlite-ai/boxlite/blob/0037a3462bc1832e7fde476264063eb18c379e34/src/boxlite/src/runtime/rt_impl.rs#L878-L954
[e2b]: https://docs.e2b.dev/api-reference/process/start
[e2b-sdk]: https://github.com/e2b-dev/E2B/blob/3b5bddd7d9c47439c782a8e32d32eaf6b977c5d4/packages/js-sdk/src/sandbox/commands/index.ts#L450-L521
[k8s]: https://github.com/kubernetes/enhancements/blob/f14d7a29aef265cbe175e3fc7108366015163004/keps/sig-api-machinery/4006-transition-spdy-to-websockets/README.md#L442-L449
[daytona]: https://github.com/daytona/clients/blob/83c6c90d5a344a18ea4e587da3747f0ed6caf248/sdk-typescript/src/v2/ProcessRun.ts#L98-L135
[retry]: https://www.rfc-editor.org/rfc/rfc9110.html#section-9.2.2
