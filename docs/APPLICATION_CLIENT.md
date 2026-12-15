# 普通应用发送通知

`ApplicationClient` 让已获授权的本地业务应用向受管会话提交文字意图，并按原业务 key 查询结果。应用无需运行模型或安装 Session 插件。Rust coordinator 和 outbox 保存会话绑定、意图及发送尝试；多个应用共用桌面队列。架构边界见[通道订阅合同](CHANNEL_SUBSCRIPTIONS.md)。

## 已绑定的接收会话

接收方要求先固定宿主会话时，在网关私有策略对应的 `session_bindings[conversation_id]` 中设置 `require_bound_session: true`，与 `session_ref`、`thread_id` 一起审核。`binding` 和 `inbox_claim` 均重新核对当前宿主、owner、epoch 和会话。未固定或不匹配时返回 `binding_changed`。此模式的 `inbox_status` 省略空的 `session_ref`。旧策略可继续首次领取，宿主未固定时 `binding` 保留空会话且不返回线程。

宿主会话匹配后，`binding.thread_id` 取自该应用在该会话上的授权，不能由请求提供。它证明策略指定的线程，实际原生线程须由接收方另行比对。变更线程时同步轮换授权和 owner 代次。该接口不执行首次固定，也不授予发送权限。宿主经[单群 owner 交接](MANAGED_CONVERSATIONS.md#单群-owner-交接)固定的线程也由 coordinator 核对，与策略不一致时同样返回 `binding_changed`。

### 收件列表分页与领取结果

`inbox_status` 不带分页参数时保持原合同，返回该会话全部 delivery。历史较长时整份结果会超过网关和客户端的 1 MiB 响应上限，返回 `backend_unavailable`。新调用方使用有界形式：加入 `after_delivery_id`（不含该 ID，默认 0）或 `limit`（1 至 200，默认 50）任一参数，即按 delivery ID 升序只返回一页，并附 `has_more` 和 `next_after_delivery_id`。下一页把 `next_after_delivery_id` 作为新的 `after_delivery_id`。宿主还按序列化大小截断单页，返回行数可能少于 `limit`，以 `has_more` 为准。读取一条已知 delivery 时传 `after_delivery_id = delivery_id - 1`、`limit = 1`，再核对返回行的 `delivery_id`。

```json
{"conversation_id": "0123456789abcdef0123456789abcdef", "after_delivery_id": 0, "limit": 50}
```

分页只读，不领取，也不确认处理。两页之间记录可能变化，需要一致结论时以 `inbox_show` 和 `transport_status` 为准。`transport_status` 只读一页处于 reserved 或 recorded 的 turn，不随历史长度增长；超过一页时返回 `backend_unavailable`。

升级顺序：先换 Rust `wx-cli`，再换网关和客户端。新 CLI 配旧网关时行为不变。新网关遇到尚不支持分页的旧 CLI 时，`transport_status` 退回旧的不分页读取，仍受 1 MiB 响应上限约束；显式分页的 `inbox_status` 返回 `backend_unavailable`。这只是过渡状态，不要长期混用。

`inbox_claim` 只有三种结果。`claimed` 才带 delivery、token（48 位十六进制）和冻结范围。`empty` 表示当前没有可领取的 delivery。`session_busy` 表示该固定 Session 正在处理另一会话的 turn 或有效领取。后两种都是“未领取”：没有 token，宿主没有写入，稍后可再次调用。

## 其他项目从哪里接入

公告采集、日报或业务告警项目走“业务程序 → 应用客户端 / 鉴权网关 → Rust outbox → 微信宿主共享桌面执行器”。它们不依赖 Codex 聊天冷唤醒、App Hook 或 Session 插件。跨机器调用优先使用下文的鉴权网关；只有与微信运行环境同机的可信程序才直接使用 `ApplicationClient`。

业务项目只需安装 Python 3.9+ 的 `wx-agent` 包，安装方法见[操作指南](OPERATING_GUIDE.md#1-安装)，并取得本项目独立的私有客户端配置。远端调用方不需要微信数据库、Rust CLI、原生助手、模型登录或管理员 SSH 凭据。微信宿主仍须准备自己的 Rust CLI、原生助手和授权通道状态，客户端安装不会部署它们；模型登录不是应用发送的依赖。

首次实际使用前，微信宿主维护方提供稳定的 `application_id`、明确的目标 conversation ID 范围、仅含 `send` / `result` 的网关授权，以及专用受限 SSH 连接。维护方还须核对绑定当前为 `active` / `authorized`、配置 owner/epoch 有效、发送执行器正在运行，且桌面发送已经正常启用。`send_text` 只负责入队，不会启动执行器、解除暂停、切换 owner 或启用自动回复；验收过发送能力不等于一个新业务项目已经开通。

业务项目保存公告 / 日报与原 request key 的对应关系及查询结果。单条公告可用稳定来源 ID 的摘要组成 key，日报可用日期、目标及明确的版本组成 key；不要用发送时间或每次重试新生成的随机数。公告采集、筛选、业务去重和内容整理由业务项目负责，微信发送尝试与结果以 wx-cli 的原 outbox 为准。

## 日报长度与分段

每条文字最多 2000 个 Unicode 字符（按 Python 字符计数），且 UTF-8 编码不超过 16000 字节。正文不能为空，不支持末尾换行或禁止的控制字符。应用客户端在任何子进程和意图写入前校验这些条件，非法文字返回明确的 `invalid_text`；提交后超时或结果不明仍保留为未知，不能据此重发。

较长日报可在业务项目中按公告条目分段，保留完整信息，每段带 `1/N` 等顺序标记；标记也计入上限。先冻结整份日报版本、总段数、每段正文及摘要和稳定 key，例如 `digest-20261104-target-v1-p01`。同一批次重启后沿用原清单，不重新随机编号或改变已提交段的内容。

当前应用网关没有额外的 batch/part_index 参数；每段分别用 `send_text` 提交。业务方在前一段查询达到 `ui_observed` 后再提交下一段；`pending` 时继续查询，未知或拒绝时停止后续段并核对原请求。整份日报分别记录部分已入队、部分本地已观察、全部本地已观察和独立收件确认，第一段完成不代表全部完成。共享桌面执行器始终由微信宿主运行，业务项目不另建发送器。

## 本地入门

1. 安装 `wx-agent`，准备现有的 `wx-cli`、受管会话配置、coordinator root 和目标 channel state dir。确认目标绑定处于 `active`、`reply_policy=authorized`，取得该绑定的 `owner` 与 `epoch`。本客户端不会替应用更换 owner。
2. 将[合成配置样例](../examples/application-config.synthetic.json)复制到仓库外的私有文件，替换为本机**规范绝对路径**、获准的 32 位十六进制 conversation ID、当前 owner 和 epoch。配置文件必须由当前用户持有，权限为 `0600`，且不是符号链接或硬链接。`application_id` 固定为本应用的稳定命名空间。
3. 用[本地通知样例](../examples/application-notifier.py)提交一次意图，之后用同一个本地 key 查询。以下命令的路径与 ID 都是合成占位值；执行前须替换为获授权的私有配置。

```sh
printf '%s' 'Synthetic notice' | python3 examples/application-notifier.py \
  --config /ABS/private/app-a.json send \
  --conversation-id 0123456789abcdef0123456789abcdef \
  --request-id notice-001 --text-stdin

python3 examples/application-notifier.py \
  --config /ABS/private/app-a.json status \
  --conversation-id 0123456789abcdef0123456789abcdef \
  --request-id notice-001
```

另一应用使用自己的 `application_id`（例如 `app_b`）、独立配置与稳定本地 key。`app_a` 的 `notice-001` 冻结为 `app_a.notice-001`，`app_b` 的同名 key 冻结为 `app_b.notice-001`；这两个完整 ID 不冲突。`send_text()` 和 `status()` **都接收原始本地 key** `notice-001`，而不是返回的完整 ID。业务重试须沿用原 key 与完全相同的内容；改变已用 key 的正文会被拒绝。`send_text()` 使用 `--no-wait` 入队，不等待桌面执行。

`send_text()` 在新发送前检查固定的 owner、epoch、控制状态及回复授权，并将应用 ID 冻结为 Rust outbox 的 `publisher_id`。该字段与业务 owner 分开，重启或交还不会改变；已有 ID 也不能更换 publisher。`status()` 只读原会话中属于本应用 publisher 的请求，即使本应用后来续授权到新 owner/epoch，仍可查询自己的旧结果；旧记录的 `NULL` publisher 不会被冒认为本应用。查询不会重新发送。超时或返回不明时，保留原 key，检查原请求状态，不能改 key 重投。`pending` 是排队状态，`ui_observed` 是本地界面证据，均不等于收件人确认。

用户撤销旧发送后，`status()` 保留原 outbox 的 `status`，并返回 `cancelled: true`、`dispatch_status: "done"` 和 `dispatch_result: "cancelled_by_user"`。例如原结果 `indeterminate` 仍表示投递情况未知，取消只关闭今后的执行资格。应用应停止该意图的提交、轮询推进与批次续发，不能换 key 绕过取消。取消元数据按本会话和原 request ID 单独查询，不读取其他会话的调度列表；操作入口见[用户撤销未完成的发送](MANAGED_CONVERSATIONS.md#用户撤销未完成的发送)。

`ApplicationClient` 是**可信本机配置适配器**，配置限定会话范围并固定 owner/epoch。独立应用凭据和远端能力由下述 gateway 负责；本地适配器本身不隔离同一系统用户拥有任意 shell 权限的程序。图片发送后置。

## 鉴权远端接入

网关是一次性 stdin/stdout JSON RPC，不启动模型或额外消息账本。`wx-agent-gateway --config POLICY request` 校验应用 token 的 SHA-256 摘要、允许会话和权限；`wx-agent-gateway-client --config CLIENT METHOD --params-stdin` 可直接调用或经已有 SSH alias 调用它。正文和 token 都从 stdin 传送，SSH 命令不携带它们；transport 超时不自动重试。

使用[网关策略样例](../examples/gateway-policy.synthetic.json)和[客户端样例](../examples/gateway-client.synthetic.json)准备私有 `0600` 文件。为实际应用生成独立随机 token，客户端保存原值，策略只保存摘要；样例 token 仅供合成测试。策略中的 `client_config` 指向上文应用配置。`send` 允许提交，`result` 允许查询本应用原请求；`inbox` 用于明确绑定 Session 的业务订阅，须额外指定固定 `session_ref` 和 `thread_id`。只发通知的应用不授予 `inbox`。

远端客户端在样例中增加 `ssh_target`，值为已配置的 SSH alias；`command` 保持指向微信宿主上的绝对网关程序、`--config`、私有策略路径、`request` 这四项。客户端使用非交互 SSH 和连接超时，不修改 SSH 配置。

可选 `ssh_config` 指向本机规范绝对路径、权限为 `0600` 的项目私有 SSH 配置，客户端以 `-F` 读取它。给业务应用分发连接时，应提供只能执行网关请求的专用受限凭据；管理员的通用 SSH 连接不等同于应用权限边界。网关令牌仍按应用及会话限定能力，不应把管理员私钥交给业务应用。

```sh
wx-agent-gateway-client --config /ABS/private/app-client.json send_text --params-stdin \
  < /ABS/private/send-parameters.json
wx-agent-gateway-client --config /ABS/private/app-client.json result --params-stdin \
  < /ABS/private/result-parameters.json
```

`send-parameters.json` 的合成示例：

```json
{
  "conversation_id": "0123456789abcdef0123456789abcdef",
  "request_id": "notice-0123456789abcdef-v1",
  "text": "公告通知\n标题：合成项目\n来源：合成来源\n链接：https://example.com/notices/001"
}
```

对应的 `result-parameters.json` 使用同一个原始业务 key：

```json
{
  "conversation_id": "0123456789abcdef0123456789abcdef",
  "request_id": "notice-0123456789abcdef-v1"
}
```

发送参数只含 `conversation_id`、原本地 `request_id` 和 `text`；查询去掉 `text`。接口不接受临时 owner、执行路径或任意命令。跨群、错误凭据及无权限方法在处理前拒绝。冻结事件按 delivery 范围分页，终结旧 Session 的 transport 与重新授权新的业务处理分别核验。源码/合成检查和真实 SSH/微信收件分别记入[实施记录](MULTI_CONVERSATION_IMPLEMENTATION.md)，不能互相代替。

当前应用客户端只提供文字通知和原结果查询，不提供图片发布方法或 HTTP 发送服务。图片及配文已在通道共享队列另有实机证据，不能据此推断应用网关有 `send_image` 接口。每个新业务项目仍须核对自身目标和凭据，做一次有界端到端验收；API 成功入队、`ui_observed` 与收件人确认分别记录。网络超时或结果未知时查询原 key，保留原记录，不换 key 重投。

授权订阅的 queue snapshot 回复还使用元数据接口 `complete_observed_reply`：它同时要求 `inbox` 和 `send`、固定原 Session、原 lease/current epoch、规范 publisher 回复 key 及原 attempt 1 的正向出站记录。它只关联原请求并登记 `reply` 决定，不提交消息或执行 GUI。普通 `send/result` 应用不能调用它。完整配置和按需回复规则见[Session 插件](SESSION_PLUGIN.md#对询问我们的新消息按需回复)。

## 只核对当前会话的一笔文字请求

应用需要判断一条文字是否已尝试发送时，先按原会话和原业务 key 调用 `receipt`。这个方法不领取消息，不启动执行器，不打开通用 `outbox show`，也不初始化或迁移历史库。接入前确认网关、客户端和 Rust 可执行文件均支持此方法。旧版本拒绝时保留原请求，交宿主维护者核对。

1. 在应用的私有策略中明确授予 `receipt`。只读核对应用的 `permissions` 可以仅为 `["receipt"]`。已有 `send`、`inbox` 和 `result` 均不会自动获得这项能力。
2. 将目标会话同时列入应用配置与策略的 `session_bindings`，填写已核实的 `session_ref` 和 `thread_id`。宿主检查当前有效的会话绑定、原经办及代次、通道与会话标识、原发布应用及文字请求。线程 ID 来自私有策略，发件记录没有独立的线程字段。调用方仍须确认其运行线程。多项权限使用同一组绑定，不能为增加回查范围而扩大现有收件权限。
3. 使用上文的 `result-parameters.json`，仅传入原 `conversation_id` 和未加应用前缀的 `request_id`。客户端仅加一次应用前缀。

```sh
wx-agent-gateway-client --config /ABS/private/app-client.json receipt --params-stdin \
  < /ABS/private/result-parameters.json
```

成功响应的 `result` 仅含 `status` 和 `attempt_number`，例如 `{"status":"ui_observed","attempt_number":1}`。没有消息正文、摘要、目标、文件路径或原始证据。

| 状态 | 如何处理 |
| --- | --- |
| `managed_queued`，第 0 次 | 已有原意图，尚无发送尝试。登记后可能还未进入派发队列。保留原请求。 |
| `attempt_recorded` 或 `indeterminate` | 已有尝试，结果未确定。停止重发，按原记录查明结果。 |
| `ui_observed` | 本机已观察到出站。需要独立证据才能向业务方报告收件。 |
| `recipient_confirmed` | 原记录已有收件确认。业务事项是否解决仍需另查。 |
| `failed` | 第一次尝试明确失败，派发已阻塞待宿主复核（第 1 次）；或结果不明的尝试已被证明从未提交，派发已结束（原次数）：维护者经 `dispatch abandon-unsent` 复核（`abandoned_pre_submit`），或文字发送按钮守卫拒绝（`text_button_guard_rejected`）。都不会自动重试。不要用同一 key 重发。 |

派发已撤销、因其他原因被阻塞、仍由执行器持有，或与发件记录冲突时，回查会拒绝提供结论。查询本身不读取外部凭证文件。未命中、绑定过期、权限不符、历史记录不完整、图片或结果未知时，均不得据此重发。原有 `result` 保留原应用的历史查询语义，交还后仍可能读到自己发布的记录。它与此处的只读范围不同。不要自动切换接口或改用[本地原经办入口](MANAGED_CONVERSATIONS.md#本机原经办核对一笔文字请求)。

## 微信宿主持续运行发送执行器

业务应用在自己的 Worker 中生成和提交日报；微信宿主另行运行唯一共享执行器，无需启动模型、收件处理或 Session 插件：

```sh
wx-agent dispatch --config /ABS/private/conversations.json run --seconds 3600
```

已有执行器时复用它。需要控制电脑离线后继续工作时，在微信宿主用系统进程管理器托管这一入口；macOS 可参考[合成 LaunchAgent 样例](../examples/desktop-executor.synthetic.plist)，将所有路径和标签替换为实际部署值，并预建私有日志目录及文件。样例每小时正常结束一个有界执行周期，由 `KeepAlive` 拉起下一周期；`SIGTERM` 请求当前周期在正在执行的有界操作后退出。相同 coordinator root 的 `executor.lock` / `sender.lock` 仍负责排他，不为每个应用另起桌面执行器。

持续运行与发送授权分别配置：维护方只为明确获准的目标设置 `authorized`，保留原 owner，按实际新 epoch 续本应用授权。执行器本身不启动模型或自动回复；失效授权、人工接管、未知尝试和桌面暂停仍受原合同约束。系统重启进程不能自动执行 `review`、解除暂停、恢复旧意图或删除状态。原生助手签名和权限保持固定，Python 或进程管理配置更新不重建它。

进程存活、桌面可用和实际投递分别核对。macOS 图形登录、微信登录、未锁定的控制台和现有原生权限是桌面发送前提；控制电脑离线与微信宿主锁屏、登出或重启是不同场景。部署进程后仍需用明确授权的业务请求核对一次 attempt、精确源事件和结果查询，独立收件另记。

实机证据包括两个应用各经受限鉴权 SSH 发出一次文字，均为一次 attempt、`ui_observed`，用户分别确认目标、内容、换行及各收到一次；鉴权、跨范围、无 shell/PTY 探针通过。另一物理宿主的只读 inbox API，以及已加载原 App 宿主的 queue snapshot 处理各有独立证据。图片队列、30 条交替文字和人工接管的后续结果见[实施记录](MULTI_CONVERSATION_IMPLEMENTATION.md)；自动冷唤醒与旧 App Hook 回调不计入已通过范围，也不构成本页应用发送的前置依赖。

## 按原 delivery 创建一次回复

适用于独立应用明确决定回复一条新 delivery 的场景。默认关闭。宿主须先升级 Rust coordinator，再升级网关和客户端，并确认同一群只有一个负责回复的应用。每个参与群都要预先绑定长期 Session。不要用此入口接管旧的领取记录、补发历史消息或自动回复所有群消息。

### 启用条件

- 使用单独的私有应用配置。在网关的同一应用授权中同时列出 `observed_reply`、`inbox`、`send`、`result`。在每个 `session_bindings[conversation_id]` 中固定 `session_ref`、`thread_id` 和 `require_bound_session: true`。应用配置固定当前 owner、epoch 和目录。发件人身份只能来自认证和宿主配置。
- 调用 `binding`，检查返回的 `application_id`、`observed_reply: true`、`control: "active"`、`reply_policy: "authorized"`、owner、epoch、`owner_session_ref` 和 `thread_id` 与预期完全一致。旧网关没有能力标记时停止，不能降级发送。
- 开启后，该应用不能调用通用 `send_text` 或 `complete(decision="reply")`。独立的 `receipt` 权限仍按上节使用，不提供新建或关联能力。原有非参与应用的通知和旧式 `complete_observed_reply` 保留原合同。
- 升级前先停止旧写者，逐案清点旧领取、旧意图、活跃派发和未知回执。旧请求必须按原身份核实并处理。新协议不会推断历史任意业务 key 和某个 delivery 的关系。禁止旧版写者与本协议混用。
- 宿主若运行过本功能的未发布版本，升级前先只读检查 `sqlite3 /ABS/private/ui/coordinator.sqlite3 "SELECT sql FROM sqlite_master WHERE name LIKE 'publisher_reply_%'"`。本版的 `publisher_reply_claim` 以 `id` 为主键，`publisher_reply_creation` 有 `claim_id` 列；没有输出表示尚未建表，首次可写打开时自动创建。若输出是更早的形状（两表都以 `delivery_id INTEGER PRIMARY KEY` 为键，没有上述列），新版不迁移也不改写它：其他会话和未参与应用照常领取、决定和发送；所有按原 delivery 回复的操作，以及旧表中已有记录的 delivery 上的任何领取、决定和收尾，都返回错误并交维护者逐案复核。

### 请求和恢复

1. 按顺序调用 `inbox_claim`、`reserve_turn`、`record_turn`。每次签发新令牌的领取都记录一代不可变的领取记录：原应用、会话、线程、owner、epoch 和令牌摘要。新建只接受持有当前令牌、且已记录原 turn 的那一代；创建证明绑定这一代。曾被任何一代领取过的 delivery，未参与的调用方不能再用 `complete(decision="reply")` 登记旧式回复，只能登记 `skip`、`defer` 或 `draft`。领取过期、owner 用 `inbox resume` 放回、接管与交还、`configure` 或换代后结束 turn 使 delivery 回到可领取状态时，原应用再次领取即成为新的一代，未参与的调用方也可以领取；旧代令牌不能再新建、派发或关联。一个 delivery 一生只有一次创建，之后任何一代再创建都只得到 `already_created` 或 `creation_conflict`。
2. 在应用自己的持久业务记录中**先冻结**应用、群、owner、epoch、Session、线程、delivery、原 turn、回复决定、原键、`creation_id` 和 `text_sha256`，再发一次创建请求。每个决定只生成一次 `secrets.token_hex(16)`。摘要按发送文字精确 UTF-8 字节计算 `hashlib.sha256(text.encode("utf-8")).hexdigest()`，保留空格和内部换行。不得修剪、规范化或在进程重启时生成新标识。
3. 三个 RPC 共用下列合成参数，实际调用使用各自的原值。请求中的本地键严格为 `reply-{conversation_id}-{delivery_id}`。传递应用前缀、路由、路径或其他多余字段都会被拒绝。

```json
{
  "conversation_id": "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
  "delivery_id": 9,
  "turn_id": "synthetic-turn",
  "request_id": "reply-aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa-9",
  "creation_id": "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb"
}
```

| 方法 | 在共同参数上增加 | 有效结果 |
| --- | --- | --- |
| `create_reply_once` | 原领取 `token`、精确 `text` | 仅新建成功返回 `managed_queued` 和次数 0。此时没有发送尝试。 |
| `reply_result` | 无 | 只读原创建记录。原 turn 已关联、已结束，或其后发生接管、交还或不改变 owner 的 `configure` 时仍可查证。 |
| `complete_observed_reply` | 原领取 `token`、非空 `reason`，最长 512 字节 | 只关联原已观察到的第一次尝试。仅返回原 `delivery_id`、`decision: "reply"`、`status: "replied"` 和完整 `request_id`。 |

前两项均只返回 `application_id`、`conversation_id`、带应用前缀的 `request_id`、`creation_id`、`text_sha256`、`status` 和 `attempt_number`。调用方逐项比对冻结记录。网关不会返回正文、路径或原始证据。`reply_result` 的状态只有 `managed_queued`（次数 0），或 `attempt_recorded`、`ui_observed`、`recipient_confirmed`、`failed`、`indeterminate`（次数 1）。

宿主明确拒绝时返回下列错误码。它们都没有写入任何记录，与 `result_unknown` 不同：

| 错误码 | 方法 | 含义与处理 |
| --- | --- | --- |
| `already_created` | `create_reply_once` | 该 delivery 已有完全相同的创建，`creation_id`、原键、原 turn 和文字摘要都一致。用原参数查 `reply_result`。 |
| `creation_conflict` | `create_reply_once`、`reply_result`、`complete_observed_reply` | 该 delivery 已有不同的创建，或其规范键已被旧入口或其他应用占用；关联时还包括创建属于另一代领取（例如原 turn 结束后重新领取的新一代）。停止并交宿主复核，不得换键或改 `creation_id`。 |
| `not_found` | `reply_result`、`complete_observed_reply` | 该 delivery 还没有任何创建，规范键也未被占用。创建是单一事务，所以此前未知的创建没有提交。可用完全相同的冻结参数再调用一次 `create_reply_once`；并发或重复调用只会得到 `already_created`。关联时表示没有可关联的回复。 |

4. 创建后或进程重启时只用原参数查 `reply_result`。处于 `managed_queued/0` 或 `attempt_recorded/1` 时等待原记录变化。只有 `ui_observed/1` 或 `recipient_confirmed/1` 能关联。前者仅证明本机观察到出站。`failed/1` 表示派发已停止且这条回复确定没有发出：第一次尝试明确失败、宿主已阻塞该派发；或结果不明的尝试经维护者 `dispatch abandon-unsent` 复核为未提交（`abandoned_pre_submit`），或被文字发送按钮守卫拒绝（`text_button_guard_rejected`），派发已结束。（`image_prepare_rejected` 同样证明未提交，但只出现在图片发送上。）这些都永不重试：用 `finish_turn(status="failed")` 释放 Session，再用 `complete` 登记 `skip`、`defer` 或 `draft`，不要再创建。派发在任何尝试之前被宿主阻塞时，`reply_result` 仍为 `result_unknown`，交宿主复核；复核后同样可以 `failed` 结束并登记非回复决定，此后该回复不会再发送。结果不明、活跃写入、权限变化或任一身份和摘要不符都要暂停复核。网络超时和 `result_unknown` 不允许换键；只有 `reply_result` 明确返回 `not_found` 后，才可按上表用原参数再创建。
5. 先确认 `inbox_show` 已为 `replied`，关联完整原键，再从 `transport_status` 核对同一条 `recorded` turn 和原 `transport_token`，调用 `finish_turn(status="completed")`。完成关联时领取令牌清空，transport 令牌仍供收尾使用。若关联响应丢失，先读原决定，禁止再次盲写。若已是 `replied/completed`，核对已无活跃 transport 即可。创建后只有派发已经停止（第一次尝试明确失败、尚未尝试即被阻塞，或已证明未提交）时才能以 `failed` 或 `interrupted` 结束，结束即让该回复永不发送；派发仍在排队、执行或结果未知时会被拒绝。与旧路径一致，owner 代次变化后原应用仍可找到并结束自己的这一 turn；未关联的领取随后回到当前 owner 和代次，可按第 1 步重新领取。若回复已观察到出站，之后才发生接管与交还或不改变 owner 的 `configure`，原领取仍按 delivery 自己的 owner 和代次查 `reply_result`、关联并以 `completed` 结束：这只记账，不新增发送。网关此时与收尾一样只要求应用授权的代次不高于当前代次、领取代仍是原应用和原 Session，不要求当前绑定的 Session；宿主按创建所属的那一代核对原派发和发件记录。新建仍需当前绑定。
6. 发布应用的 turn 处于 `reserved` 或 `recorded` 时，宿主拒绝改变 owner 的 `configure`，错误中给出 delivery、发布应用和收尾命令：换了 owner 之后，原应用就无法再查证、关联或结束这条 turn。先让应用按第 4、5 步结束它，再改 owner。应用已不可用时，由本机维护者处理（`TRANSPORT_TOKEN` 取自 `wx-cli coordinator --state-dir … inbox show --delivery-id N --owner 当前OWNER` 的 `transport_token`，`THREAD` 为策略中的固定线程）：
   - 回复已观察到出站：`wx-cli coordinator --state-dir … inbox link-created-reply` 从标准输入读入 `{"scope": {...}, "token": "TRANSPORT_TOKEN", "reason": "..."}`，`scope` 为原创建的完整范围（会话、channel 目录、delivery、delivery 自己的 owner 和代次、发布应用、Session、线程、原 turn、带前缀的原键、`creation_id`）；再执行 `inbox finish-turn --delivery-id N --token TRANSPORT_TOKEN --status completed --reply-publisher APP --reply-thread THREAD`。
   - 没有创建，或回复已停止（明确失败、已阻塞、已证明未提交）：`inbox finish-turn … --status failed`（或 `interrupted`），同样带 `--reply-publisher`、`--reply-thread`。
   - 回复仍在排队：先 `takeover`，排队的派发在任何尝试之前被阻塞；再以 `failed` 结束 turn，delivery 回到当前 owner 和代次；然后 `handback`。
   - 结果不明：先按派发复核流程处理，不能直接结束。
   结束后再执行改 owner 的 `configure`。turn 以 `interrupted` 或 `failed` 结束且没有登记决定时，新 owner 用 `inbox resume` 接手该 delivery。未参与应用的 turn 不受此限制，仍按旧路径在改 owner 后由原调用方结束。

用户撤销已创建的回复后，`reply_result` 仍返回 `result_unknown`。宿主核对原请求、正文摘要和发件记录，确认尚未尝试或首次尝试明确失败后，原应用才能以 `failed` 或 `interrupted` 结束该 turn，随后可登记非回复决定。取消不会恢复原派发，也不允许再次创建回复。若原尝试的投递结果仍不确定，取消只能阻止后续执行，不能据此结束该 turn 或跳过这条消息。

### 存储约束和验证

原子创建沿用宿主的 coordinator 与托管 outbox。两库须为已存在的私有本机 SQLite 文件，使用 DELETE 回滚日志和 FULL 同步。一次事务同时写入原文字意图、唯一派发引用和不可变创建证明。旧规范键即使尚未尝试也不得借用或补派。派发领取、执行前、关联和收尾均重验原绑定与摘要。实际发送仍由原执行器和桌面互斥锁负责。回退前停止新写者，保留两库与创建证明，先清点未决工作，禁止让不认识这些约束的旧执行器接管未决键。

离线回归使用合成目录和测试二进制，无须微信或真实业务库。构建与安装测试 wheel 后，在仓库根运行 `python3 -m unittest scripts.test_observed_gateway scripts.test_gateway_integration scripts.test_observed_reply_completion scripts.test_coordinator_handoff`。这些测试显式模拟本机观察，验证原子回滚、并发去重、跨应用与跨代拒绝、派发前摘要变化、旧键隔离、恢复顺序和旧入口兼容性。另运行 `packages/wx-agent/tests/test_observed_reply.py` 中的响应边界测试。合成结果不能证明真实送达。
