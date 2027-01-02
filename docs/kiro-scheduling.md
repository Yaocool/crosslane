# Kiro 账号轮换与模型分流

升级 CLI 和运行中的 daemon 后，执行一条命令即可开启动态调度。

```sh
crosslane pool scheduling enable
```

默认优先使用普通映射选出的 Claude 型号，未命中时沿用请求型号。普通名额和可借名额用完后，符合条件的新增请求转给非 Claude 组的 `gpt-5.6-terra`。多次可信目录确认该型号或整组 Claude 消失后，Terra 可接管符合条件的请求。Claude 恢复可用名额后，新请求优先回到实际调度型号。已发送的请求继续在原账号执行。

无论是否开启调度或配置普通 `model-map`，Kiro 都会解析模型版本。普通映射按客户端原始 ID 匹配一次，随后在服务可用的账号目录中解析映射目标或原始 ID。优先使用同版本及其别名，缺少该版本时选择同系列中最接近的低版本。例如目录中有 Opus 5、5.5 和 5.7 时，`claude-opus-5.6` 和 `claude-opus-5-6` 都会使用 `claude-opus-5.5`。调度、容量分流和价格检查按解析出的型号执行。要求原型号的请求、`direct` 和固定账号组映射仍保留精确型号约束。

- 首次默认只调度无标签账号，已有范围会保留。覆盖所有标签可用 `crosslane pool scheduling enable --scope all`。如果原来设了单账号并发上限 1，首次开启会自动将目标并发设为 1。
- 首次目录未就绪时，命令会自动观察并等待确认。等待期间执行 `disable` 或改写配置会取消本次开启。90 秒内仍未就绪时保留观察模式，查看 `crosslane pool scheduling status` 排查。
- `crosslane config show pool` 可查看实际写入的 [`[pool.capacity_failover]` 默认配置](../crates/crosslane-core/src/config/capacity_failover.toml)。旧文件在 `enable` 时自动补齐。只想轮换可将该表的 `enabled` 设为 `false`。未开启、`observe`、`hold` 和 `disable` 时，默认分流均不生效。
- 默认 `source_models = ["claude*"]`，新 Claude 型号自动参与调度和分流。每个型号按自己的目录和容量判断，通配符不会作为型号发送给上游。再次运行 `enable` 会把与上一版完整默认配置一致的旧列表升级为通配符。自定义列表保持原样。
- 已有普通 `claude* → gpt-5.6-terra` 或 `claude-* → gpt-5.6-terra` 映射可以保留。当默认策略生效且服务获准使用的已启用 Kiro 账号全在调度范围内时，先跳过直转到当前备用型号的这类无条件映射，再按原优先级和配置顺序匹配其余规则。普通 Claude 内部映射按映射后的型号调度。显式直转、固定账号组、跨提供源和混合权重规则保留原约束。
- 限定生效时间、目标账号组的映射和 `loadbalance` 规则仍按原条件匹配。按剩余额度触发的映射需要先选出 Claude 账号，再用该账号的实际余额判断，命中后在同一账号上重新检查目标型号。严格原型号请求和已分流的请求跳过这一步。
- 多提供源服务需要显式指定 `kiro/` 前缀才能参与默认分流。预览时保留与客户端相同的前缀，并指定服务和 Key，例如 `crosslane model-map test kiro/claude-opus-5 --service svc_example --api-key ak_example`。
- 关闭调度或服务内有未纳管的账号时，原映射按原优先级生效。显式分流规则、目标预算或 `failover` 简写优先于默认策略。
- 服务和 Key 仍需有权使用源和目标，目标账号必须有可信的 Terra 目录。默认接收无状态短文本和可转换的 Claude Code 工具及历史请求。严格原型号请求、无法安全转换的请求不会经此策略转到 GPT。费用倍率上限为 2.5，覆盖 Terra 相对 Haiku 4.5 的目录价格。目标并发和启动速率由所有服务共享。
- 常规当班 60 分钟、轮休 30 分钟，每 10 分钟交接一批。可用[默认示例](examples/kiro-scheduling-default.toml)先做观察。下文以约 120 个账号、50 个在途请求说明容量估算和自定义策略。

[完整 TOML 示例](examples/kiro-scheduling.toml) 展示分组路由、授权分流和飞书告警，显式保留旧版严格轮换参数。示例服务、Key、飞书机器人及自动分流都处于关闭状态。两份示例均以观察模式启动，可以离线校验。数值用于本地演练，未经生产压测。**请勿用示例覆盖已有配置。**

### Opus 映射到 Sonnet 后如何分流

如果已有 `claude-opus* → claude-sonnet-5.5` 和 `claude* → gpt-5.6-terra`，保留两条规则即可。先升级 CLI 和 daemon，再执行 `crosslane pool scheduling enable`。

| 状态 | Opus 请求的去向 |
| --- | --- |
| Sonnet 有可用名额 | Sonnet，与直接请求 Sonnet 共用队列和容量 |
| 普通和可借名额耗尽 | 只有缺口内的合格请求转到 Terra |
| 仍有 Opus，Sonnet 已确认消失 | 按 Sonnet 的缺失证据分流，不再套一遍普通映射 |
| Sonnet 恢复 | 新请求优先用 Sonnet，已发送的请求继续执行 |
| 观察、冻结、关闭或自动策略未接管 | 两条普通映射按原优先级执行，数值越小越优先，同值按配置顺序 |

执行 `crosslane config validate` 可查看规则名、位置、优先级遮挡和处理建议。如果希望关闭调度后仍优先走 Sonnet，应让 Opus 规则排在通配前。更换默认备用型号时，如果现有通配规则会在直转和自动分流之间改变用途，CLI 和 daemon 在应用前会拒绝该变更。请同步修改通配目标，或明确指定规则类型。

需要覆盖默认行为时可单独选择下列规则。命令中的 `--kind` 对应配置里的 `type`。

```sh
# Sonnet 满载或缺失时用 Sol。其他型号仍用默认 Terra。
crosslane model-map add --name sonnet-sol --kind fallback --source 'claude-sonnet*' --target gpt-5.6-sol

# 让一类请求直接使用 GPT。优先级仍与普通映射一起比较。
crosslane model-map add --name haiku-direct --kind direct --source 'claude-haiku*' --target gpt-5.6-terra --priority 0
```

- `fallback` 按实际调度型号独立排序。仅支持当前 Kiro 实例的单个 GPT 目标，使用非 Claude 账号组。同一目标共用并发和速率预算。命中后遇到权限、成本、健康或预算限制时，继续等主模型或返回受限原因，不再尝试 Terra。手写策略、观察、冻结和关闭时这类规则休眠。
- 临时 `fallback` 规则到期或撤销后，原规则的预留不会恢复。若 Claude 仍整组缺失，原授权范围和目标未变且允许 `allow_empty_start` 时，调度器会从原规则重新生效时起，用两轮新的完整目录复核缺失。切换规则不会延长原有质量验收的有效期。
- `direct` 在关闭调度时也会检查原始模型和目标模型权限。请求要求原型号时不能换型号。跨提供源时需要在来源端开启 `allow_cross_provider_fallback`。余额条件命中后仍会在同一账号复核目标。
- 普通纯 Claude 加权映射只选一次，重试沿用该结果。同一 Kiro 实例内，Sonnet 权重为 1、GPT 权重为 0 时，仍按 Sonnet 调度。含跨提供源目标的规则即使暂时将远端权重设为 0，也会锁定提供源，避免批次中途改权重导致后续请求改道。映射后的型号也用于成本倍率检查。
- 如保留了具体的 `source_models` 列表，原始型号不在列表时，只有跳过旧通配直转后优先级最高的普通规则将请求映射到列表内的 Claude 型号，才会接管旧通配规则。加权映射要求所有可选目标都在列表内。
- 单型号消失需要可信历史或明确授权及两轮完整目录确认。仅匹配 `claude*`、扫描失败、权限被拒或过期缓存均无法证明新型号消失。只有 GPT 账号时，启用检查会按服务和 Key 的权限、普通映射优先级和映射后的备用规则确认可用路径。被覆盖的规则和无权请求的来源不能作为启用依据。

### 预览、状态与历史请求

```sh
crosslane model-map test claude-opus-5 --service svc_example --api-key ak_example --explain
crosslane --json model-map test claude-opus-5 --service svc_example --api-key ak_example --scenario shortage
crosslane pool scheduling status --model claude-sonnet-5.5 --service svc_example --api-key ak_example
crosslane logs show --provider kiro --tail 20
crosslane logs trace trace_0123456789abcdef0123456789abcdef
crosslane --json logs trace trace_0123456789abcdef0123456789abcdef
```

`--scenario` 支持 `current`、`shortage`、`model_absent`、`group_absent`、`recovered`。预览假定无状态短文本，只修改本次假设，不发推理、不刷新目录、不占用名额或启动令牌。用 `scenario_applied` 判断假设是否适用。加权映射列出各分支，账号余额条件待选定账号后确认。请提供服务和 Key ID 或名称，避免使用密钥。只指定 Key 时，账号列表限于该 Key 能通过已启用的 Kiro 服务访问的账号。缺少完整范围时，诊断显示 `missing_scope`。

`logs show`、`logs follow` 和 `logs trace` 按顺序展示模型 ID 和每次变更的原因。例如，客户端请求先命中映射，再解析到较低版本，主模型满载后分流到 Terra。

```text
模型链路  claude-sonnet-7.1 → claude-opus-5.6 [模型映射 · to-opus] → claude-opus-5.5 [同系列版本降级] → gpt-5.6-terra [动态调度分流 · kiro-claude-capacity · capacity_shortage]
```

- `--json logs show` 和 `--json logs follow` 的每条请求保留 `model_path` 数组。`model_steps` 按相同顺序记录 `model`、`reason`，以及适用的 `rule` 和 `trigger`。连续相同 ID 只显示一次。`--json logs trace` 在 `diagnostics` 下返回这两个字段。服务端终态事件中的 `model_path` 是箭头连接的文本，`model_steps` 是 JSON 编码的字符串。旧记录只可展示当时保存的信息。
- `diagnostics.routing` 中，`mapping_rule` 是普通映射规则，`scheduled_model` 是参与调度的主模型，`fallback_rule` 和 `fallback_model` 是备用策略和目标。`trigger` 与 `blocked_by` 分别说明触发和阻止原因。预览只给 `predicted_model`。
- 链路包含解析和选择过程。请求在上下文或额度检查时被拒绝，仍会保留已完成的映射和版本解析步骤。未发出的预约和本地 `count_tokens` 不算发送。
- 实际发送以调度记录为准。`sent_model` 和 `last_sent_model` 分别表示首次和最后一次实发，`attempts` 统计实际发送次数。`sends` 最多保留前 32 次，截断后仍保留最终实发模型。
- 上游失败触发模型降级时，优先从当前账号的目录选择同系列中最接近的低版本，跳过已禁用或 API Key 无权使用的模型。流式重试换账号时会重新校验最终模型。若因此再次降级，`model_steps` 会同时记录 `reason=version_fallback` 和 `trigger=account_retry`。

限定服务和 Key 查看状态时，`evidence` 给出单型号和整组证据，`capacity` 给出当前缺口和可用名额，`history` 分开记录决定、实际发送及成功时间。时间戳以 Unix 毫秒表示。下次复核时间不保证恢复。主模型已空闲但尚未发出新请求时，不能据此确认已回切。

## 1. 先确认版本和作用范围

```sh
crosslane version
crosslane config path
crosslane --json pool --provider kiro --model claude-opus-5 | jq '.scheduling_schema'
crosslane model list accounts --provider kiro
crosslane service list --provider kiro
crosslane --json config validate docs/examples/kiro-scheduling-default.toml
crosslane --json config validate docs/examples/kiro-scheduling.toml
```

- CLI 和所有服务进程都要支持该配置。旧版 `[pool.untagged]` 需要 `scheduling_schema >= 1`。使用简写或调整标签范围需要 `scheduling_schema >= 2`。应急轮换或按容量缺口分流需要 `scheduling_schema >= 3`。动态应急轮休和延期交班需要 `scheduling_schema >= 4`。目录限速配置需要 `scheduling_schema >= 5`。Claude Code 工具和历史消息分流需要 `scheduling_schema >= 6`。按具体型号配置的 Claude 容量分流预设需要 `scheduling_schema >= 7`。当前默认的 `source_models = ["claude*"]` 需要 `scheduling_schema >= 8`。映射后调度、`direct` 和 `fallback` 需要 `scheduling_schema >= 9`。已有 Claude 内部映射时，若运行中的 daemon 只支持版本 8，CLI 会在写入配置前阻止开启默认分流。详细预览另需 daemon 返回 `route_diagnostics = true`。回滚到旧程序前，先恢复其支持的配置备份，避免旧程序拒绝新规则。v2.5.6 不支持这套策略，旧进程可能忽略组约束，将别名当成普通映射处理。使用新语法前先升级程序。
- 按实例计算容量。同一上游身份只能由一个调度实例管理，多个实例须使用互不重叠的身份集合。本地数据目录锁无法防止不同目录重复导入同一个账号。
- 默认只调度无标签的 Kiro 账号。调整范围不会改变服务的账号授权、Key、模型允许列表、额度或健康检查。Copilot 不参与。
- 以账号的可信上游目录区分 `claude`、`non_claude` 和待确认。能用 Sonnet 不代表能用 Opus。曾经有 Claude 的账号不会因一次目录缩减立即进入非 Claude 组。静态目录、上游查询失败、目录过期、权限不明、排队或余额不足，都不能单独作为整组 Claude 消失的证据。
- 同一个上游身份对应多条记录时，冲突记录显示为 `duplicate_identity`，在调度摘要中计入未分组。移除重复项后仍须刷新目录，旧记录不能直接授权接管。只补齐同一账号的上游 UID 时，原有的班次和已发请求归属会保留。

### 升级后补齐配置

升级不会自动改写已有配置。迁移命令需要同时升级 `crosslane` 和运行中的 `crosslaned`。命令操作 daemon 正在使用的配置文件，路径须指向普通文件，不能是符号链接。先执行 `crosslane config migrate --dry-run` 查看待补齐的字段路径。预览的 `routing_notices` 按规则序号提示模式切换的影响。预览不显示配置值，不写盘、不备份、不重载。

`config migrate` 按新版运行时默认值补齐缺项，保留显式设置、未知字段和已有授权。新安装的 `config.toml` 已包含 `[pool.capacity_failover]`。JSON 预览中的 `added` 列出新增字段路径，数组序号从 0 开始。`capacity_reference_added` 表示补入容量分流默认字段。v2.7.0 和 v2.7.1 的服务也会为纯注释返回此标记，实际写入的容量字段以 `added` 中的 `pool.capacity_failover.*` 为准。

- 全局配置包含空的 `models.disabled = []` 和 `[model_thinking_mode]`。已有提供源、API key、代理服务、模型映射、Webhook、管理令牌按行补齐，不新增资源、凭证、提供源私有设置或可选授权。位置数组没有可补写的字段名，迁移保留原数组。
- 已配置调度时，迁移补齐目录、轮换、所有手写分流规则及已有转入目标的缺省字段。目录确认间隔默认 2 秒，刷新间隔默认 5 秒，单实例目录请求上限默认每秒 80 次，整组缺失复核间隔默认 1 秒。手写规则未指定请求类型时仍只允许 `stateless_text`。只有原来就有 `quality` 表时才补齐其内部字段。
- 未配置调度时，仅补齐调度注释示例，并更新与旧版出厂内容完全一致的目录示例。为便于以后取消示例注释，迁移补写配置时会将内联的 `pool = { ... }` 展开为 `[pool]`，保留原值和注释。`scheduling_reference_added` 表示示例是否发生变化。迁移不会开启调度。

已有具体型号列表时，`config migrate` 保留该列表。升级运行中的 daemon 后，执行 `crosslane pool scheduling enable` 才会把上一版未改动的完整默认配置升级为 `["claude*"]`。修改过来源列表、并发上限等参数的配置保留原值。如果仅手写了部分字段，补齐后恰好会和 V7 完整默认配置相同，迁移和启用会保留这张表的原有字段，缺项使用运行时默认值，避免下次启用误改手写列表。若希望这些自定义配置也覆盖后续新型号，可在 `crosslane config edit pool` 中将 `[pool.capacity_failover]` 下的 `source_models` 改为 `["claude*"]`。

迁移保留原调度模式。已处于 `enforce` 或 `auto` 且没有手写分流策略的实例，升级后同样使用默认分流。随安装位置变化的 `admin.socket` 若已省略，迁移后仍由运行环境决定。已有简写及其隐含值会保留，之后请直接修改对应字段，避免用简写和完整写法重复定义同一项。

校验通过且有变更时，daemon 先将原文件备份为同目录的 `config.toml.bak`，重名时依次使用 `.bak.1`、`.bak.2`。随后原子写入并更新配置快照，保留当前班表，不重启服务。若有尚未生效的热更新，先核对并单独处理，再执行迁移。只能通过重启生效的改动会单独提示。再次运行 `crosslane --json config migrate --dry-run` 可核实 `changed` 已为 `false`，重复迁移不会再创建备份。

已有调度的实例应重点核对省略的轮换字段。新版读取配置时，通常会为缺项采用新版默认值。若要保留旧版长班和严格库存策略，请参考[旧版示例](examples/kiro-scheduling.toml)，在升级前写明旧版本支持的原参数。迁移后用 `crosslane config show pool --effective` 和 `crosslane pool scheduling status` 核对实际生效的设置和班表。

两种兼容情况值得注意。显式使用 `strict` 时，省略的 `prefer_continuity` 和 `allow_shift_extension` 会按关闭处理。省略当班时长时，如果原有的错峰间隔或准备、临班窗口只适配旧版 180 分钟而无法适配 60 分钟，则保留 180 分钟。例如显式设置每 45 分钟错峰交接且未填当班时长，仍按 180 分钟当班。明确填入的值不会被改写。

## 2. 可选的观察和范围调整

首次可直接用命令开启观察。已有执行中的策略需要保留执行状态时，请用 `config edit pool` 修改范围，或用 `pool scheduling enable --scope all` 直接调整执行范围。`observe` 会退出执行。先确认 `models.dynamic_discovery = true`。

```sh
crosslane pool scheduling observe --tag prod --tag team-a
crosslane pool scheduling status
crosslane account list --provider kiro
crosslane pool list --group claude --phase on-duty
crosslane pool list --group non-claude --service svc_example --api-key ak_example
crosslane pool list --group pending
crosslane pool list --abnormal
```

`pool scheduling status` 显示汇总，`pool list` 列出账号名称、完整 ID 和轮换明细。自定义名称为空时使用邮箱。
`--group unknown` 包含待复核账号，`--group pending` 只看待复核账号。`--abnormal` 选出健康异常、未分组、高负载或冻结的账号。多个条件同时生效。
按服务筛选时，如果服务绑定多把 Key，需要同时传入 `--api-key` 和对应的 ID 或名称。只指定 Key 时，查询范围是绑定该 Key 的所有已启用 Kiro 服务所允许的账号并集。要验证某个服务上的映射和容量分流，请同时指定服务和 Key。旧版 daemon 无法确认仅按 Key 筛选时，CLI 会停止展示，请补传 `--service` 或升级 `crosslaned`。更多筛选示例见 `crosslane pool list --help`。

| 调度范围 | 哪些账号进入轮换与分组策略 |
|---|---|
| `untagged`（默认） | 仅没有任何标签的账号。旧配置沿用此范围。 |
| `all` | 全部 Kiro 账号，包括有标签和无标签的账号。 |
| `selected` | 账号至少有一个标签命中 `tags`。未命中及无标签的账号继续使用原调度。 |

服务仍只能使用自己的标签或显式加入的账号，显式排除优先。无标签服务不会因 `all` 自动获得带标签账号。例如，账号同时有 `prod`、`team-a`，仅选中 `prod` 时，两个原本获准使用它的服务共享同一份并发、在途请求、班次和轮休。换标签不能清除已有轮休。实例级小池人数只计算一次，不为每个标签分配一套名额。总容量充足也可能有某个服务无兼容账号在岗，可用 `pool list --service <ID>` 核对。

执行期间，重试只能从首次选账号时的授权范围与当前权限的交集中选择。服务改绑或账号改标签后，调度器会复核等待中的请求，释放已失效的排队名额。原服务的历史需求不再占用已撤销的席位，其他服务对同一组账号的需求仍会保留。账号仍命中调度范围时，换一个匹配标签不会重开班次。离开范围的当班账号先排空、轮休，再恢复原调度。在同一运行实例内，重新导入同一上游身份时，旧请求占用的名额会一起计入。

也可用 `crosslane config edit pool` 写入以下短配置。这里显式写出默认的当班时长、轮休时长和交接间隔，调度范围改为选定标签。`pool_size = 0` 自动调整人数，正整数指定期望人数。`target_concurrency` 为每个 Claude 账号的日常目标，`max_concurrency` 为上限，仍受旧的全局单号上限约束。非 Claude 组不启用动态单号限制或轮换。

```toml
[pool.scheduling]
mode = "observe"
scope = "selected"
tags = ["prod", "team-a"]
active_minutes = 60
rest_minutes = 30
batch_interval_minutes = 10
pool_size = 0
target_concurrency = 2
max_concurrency = 3
```

`--tag` 自动选择 `selected`。也可用 `--scope all` 或 `--scope untagged`，命令会移除原标签列表。手写配置时，只有 `selected` 接受非空、无重复的 `tags`。检查完成后用 `crosslane pool scheduling enable` 执行，`hold` 暂停自动调整，`disable` 保留配置并退回观察。已有义务结束前状态可显示 `retiring`。命令沿用原配置表名，保留调优参数及授权规则，校验或热加载失败会阻止生效。

### 2.1 目录变化时如何读账号状态

`account list` 增加 Claude 列和分类统计。`--json` 中每个 Kiro 账号的 `details.claude_status` 对应下表，`details.scheduling_managed` 表示是否命中策略范围（包括观察模式）。单个服务还会按授权与具体模型筛选。

| Claude 列 | JSON 值 | 含义 |
|---|---|---|
| 有 | `claude` | 可信目录包含至少一个 Claude 模型。只有 Sonnet 的账号不能因此运行 Opus。 |
| 无 | `non_claude` | 目录只包含可识别的非 Claude 模型，没有 Claude 或 `auto`，所需复核已通过。 |
| 待确认 | `pending` | 曾有 Claude 或 `auto`，最新可信目录只返回其他可识别的模型。 |
| 未知 | `unknown` | 没有具体 Claude 型号却仍有 `auto`（包括 `auto + GPT`）、空目录、未知模型族、静态兜底、过期、重复身份或其他证据不足的情况。 |

在执行或 hold 模式下，纳管账号进入待确认或未知状态后暂停接收新请求，已发送的请求继续，未发送的预约还须在发包前重新检查。默认最少需要两次独立可信结果，后一次查询须在前一次完成至少 2 秒后开始。到时仍需实际刷新成功，失败或超时不会自动放行。确认无 Claude 后还要遵守已有的排空和轮休。首次发现的纯 GPT 账号没有历史 Claude 或 `auto` 记录时可以直接归为无 Claude。

**Kiro 的 `auto` 是自动选模入口。** 请求这个模型时，账号要有可信的具体 Claude 型号，且目录中实际列出 `auto`。它与 Claude 共用账号并发和轮休。两者同时消失时，模型告警按照目录实际变化列出缺失项。若只有 `auto` 先恢复，该账号保持未知，之前的缺失确认作废。若只有具体 Claude 型号先恢复，按实际型号重新评估，仍不派发 `auto`。

只授权了 Claude 的条件分流规则不会接管 `auto`。已显式配置的普通映射、`features.default_model_id` 兜底和严格原模型请求仍按原规则执行。这里的模型 ID 与调度配置中的 `mode = "auto"` 和 `size_mode = "auto"` 相互独立。

在 `[pool.scheduling.catalog]` 中可调整 `absence_confirmations` 和 `confirmation_interval_seconds`。两次以上的复核须能在 `max_stale_seconds` 内完成。整组缺失另有独立的复查和授权规则，详见第 5 节。`pool list --group unknown` 包含所有未分组账号，`--group pending` 只看待确认。`observe` 只模拟这个过程，范围外账号仅展示最近获得的上游目录结果。

### 2.2 详细配置与旧版本兼容

下方展示当前默认的轮换参数，与短配置二选一。旧的 `[pool.untagged]` 可直接添加 `scope` 和 `tags`。使用 `[pool.scheduling]` 也可在其下增加详细子表。两个表名同时出现或同一参数同时使用简写和详细写法会被拒绝。`config show pool --effective` 以展开后的 `untagged` 结构展示。

```toml
[pool.untagged]
strategy = "rotating"
mode = "observe"

[pool.untagged.rotation]
active_minutes = 60
rest_minutes = 30
handoff = "staggered"
batch_interval_minutes = 10
reserve_ratio = 0.10
shortage_policy = "adaptive"
prefer_continuity = true
allow_shift_extension = true
max_shift_extension_minutes = 15

[pool.untagged.claude]
size_mode = "auto"
baseline_concurrency = 50
target_concurrency = 2
max_size = 60

[pool.untagged.claude.adaptive]
mode = "auto"
manual_limit = 2
max_limit = 3
target_utilization = 0.80
```

未列出的参数使用默认值。若同时修改 `[[model_mapping]]`、服务、Key 或告警，使用 `crosslane config edit` 一次提交关联变更。手动维护文件时先在副本上使用 `crosslane config validate <文件>`，再原子替换正式文件。daemon 会监听配置文件，也可执行 `crosslane config reload`。离线校验只验证结构和策略约束，无法确认目录、当前名额或真实请求时延。

|模式|实际行为|
|---|---|
|省略调度配置|首次运行保持原有调度。尚有历史班次、排空或轮休时会拒绝直接移除。恢复原块并先切到观察模式。|
|`observe`|模拟轮换并采集目录。正常请求继续原调度，组映射和自动转入不接管流量。|
|`enforce` / `auto`|启用轮换、按组筛选、等待预算及默认或手写分流。|
|`hold`|保留已批准的人数边界，继续换班、补位、轮休和健康保护。按手动上限控制，暂停自动升档和新增借用。已独立授权的整组切换仍需单独关闭。|

```sh
crosslane config show pool --effective
crosslane pool --provider kiro --model claude-opus-5 --explain
# 按实际的服务、Key ID 查看授权范围
crosslane pool --provider kiro --service svc_example --api-key ak_example --model claude-opus-5 --explain
crosslane --json pool --provider kiro --model claude-opus-5 | jq '
  .schedule | {mode, claude_accounts, non_claude_accounts, unknown_accounts,
    on_duty, ordinary_slots, queued, storage_error,
    plan: (.rotation | {inventory, reserve, ceiling, target, available,
                        required, covered, first_gap, missing_models})}'
```

先看至少一轮可验证的目录更新，再对常用型号和实际服务范围逐一检查。建议在常规名额能覆盖目标、换班有接替、存储正常时将 `mode` 改为 `"enforce"`。若需降级启动，先核对实际缺口和受影响的服务。仅靠 `account list` 的 `available` 或服务级 `ready` 不能证明指定型号有足够容量。观察阶段的模拟结果也不能替代真实请求测试。

首次从旧配置或纯观察热切换至 `enforce` 或 `hold` 时，daemon 按**即将生效的配置**重新计算可验证的容量和交接计划。默认 `adaptive` 在切换至 `enforce` 时，若触发应急轮换且至少有一个已核验、可接单的 Claude 身份，允许降级启动。显式设置 `strict` 或切至 `hold` 时不使用应急例外，自动模式要求已验证名额覆盖需求及预热目标，固定和比例模式要求能排出指定人数。若出现 `activation_not_ready`，原有配置继续生效。检查目录完整性、`rotation.covered`、目标人数和交接缺口，按实际需求修正后再试。

纯 GPT 实例只有在目录可核实且满足零 Claude 需求或明确批准空组启动等条件时才能按相应例外启用。启用空组启动例外时，至少一条获批规则必须在对应服务和 Key 可访问的账号范围内确认 Claude 缺失，且该范围内有可用的目标 GPT 型号。启动例外本身不授予改模权限。

实例已在执行时，账号减少不会单独阻止其它合法配置重载。调度器按剩余已核实容量服务并报告缺口。恢复时重新验证目录和班次，不能通过重载获得新一轮并发或清除已有轮休。

## 3. 算清人数和并发

大池是具备资格、可轮换的独立身份集合。小池是此刻在岗、可以承接请求的子集。日常可用量还要扣除型号不兼容、退避、试运行限制和已有占用。

示例按 50 路保护需求、80% 利用率和每号 2 路计算。常规名额目标为 `ceil(50 / 0.8) = 63`，需要 `ceil(63 / 2) = 32` 人。这里的 50 是在途数。若实际只有 30 路 Claude 需求且无需额外保底，可将 `baseline_concurrency` 调为 30，起始目标约为 19 人。无需把网关总 QPS、请求耗时和在途数重复相乘。

默认当班 60 分钟，轮休 30 分钟。加上 15 分钟排空预算和 5 分钟准备时间，需要两组人。常态轮换还会预留 10% 的库存，向上取整，最多预留到剩下两个身份。下表按初次排班、账号可互换、没有旧流或轮休、每号常规 2 路估算。默认计划人数包含库存不足时可临时动用的账号。

|可信 Claude 身份数|常态预留|常态人数上限|默认计划人数|默认常规名额|
|---:|---:|---:|---:|---:|
|120|12|54|32|64|
|90|9|40|32|64|
|72|8|32|32|64|
|60|6|27|30|60|
|40|4|18|25|50|
|24|3|10|21|42|
|12|2|5|10|20|
|6|1|2|5|10|
|4|1|1|3|6|
|2|0|1|2|4|
|1|0|0|1|2|
|0|0|0|0|0|

这个例子至少要有 72 个同型号身份才能常态排出 32 人。库存低于这个数时，默认策略允许应急排班。40 个身份可临时安排 25 人承接 50 路，已没有余量。24 个身份可安排 21 人，还缺 8 路。应急人数会消耗下一班的替补，不能用来承诺持续吞吐。请求集中到少数支持特定模型的账号时，按该型号重新评估可用量。

- **轮换**默认每 10 分钟交接一批。首次为错峰建立不同截止时间，首班部分成员会短于 60 分钟。补位者接续原席位的截止时间。交班后停止接新请求，已有生成自然结束后开始轮休。常态轮休 30 分钟，应急缩短轮休和有限延期见第 3.4、3.5 节。`handoff = "batch"` 可改为整批交接，换班时对后备库存要求更集中。
- **人数控制**支持三种模式。`size_mode = "fixed"` 配合 `fixed_size = 32` 固定期望人数，`size_mode = "ratio"` 配合 `active_ratio = 0.35` 按库存比例取整。两者都受轮休和库存上限约束。切回 `auto` 时移除专属字段。已知高峰可提前设置 `prewarm_concurrency = 80`，对应约 40 人，先确认已到岗和下一班余量。高峰后恢复 0。
- **单号并发**在自动模式下按真实在途和排队情况逐步调整，初始 2 路，自动上限 3。实际硬上限还会取 `claude.max_concurrent` 及正数 `pool.max_concurrent_per_account` 中较小者。要求每号最多 2 路时可将 `claude.adaptive.mode` 设为 `"manual"`、`manual_limit = 2`。此时不再自动加档或借用。
- **名额统计**按上游身份合计所有 Tag、服务和型号的占用。`active` 包含已预留未发送和已发送未释放的名额，`sent` 只包含后者。尚在排队等账号的请求不占名额。`ordinary` 是当前型号可用的常规并发上限，已占用的部分也在其中。调低上限时，已经发出的请求继续执行，尚未发送的请求按新上限复核。自动模式默认参考 5 秒持续压力和 60 秒在途 P95。Claude 请求速率快速上升时会提前复核换班计划，网关 QPS 不直接决定单账号上限。
- **突发保护**在示例中每轮最多临时增加 16 路，借用目标总量 80，授权窗口 5 秒。第三路必须属于符合条件的不同身份。连续满载 45 秒进入关注，连续满载 120 秒或连续超目标 30 秒触发高负载保护。优先打散、评估替补，保留合法普通空位。故障、共享资源不足和旧班在途均会降低实际可借量。
- **在途统计**覆盖本实例能观察到的预约和调用。首字、响应头或本地记账完成都不能提前释放仍在传输的名额。客户端中断时取消上游传输并清理本地名额，无法据此保证服务商已停止内部计算。请将客户端请求超时与上游生成时长匹配，避免过早取消后立即重试。
- **等待队列**在示例中最多登记 10 个等待项，每个请求共享 2 秒本地等待预算，约 200 毫秒复核一次。已有请求释放可提前唤醒。队满、超时或确认无可执行路径会明确失败。2 秒限制的是本地等待，完整推理及网络耗时另计。热更新 `capacity = 0` 时，新请求只能立即获取名额，已登记等待者保留顺序和原期限。调低 `wait_ms` 也会收紧已有请求的预算，随后调大不会重新计时。设为 0 会让已有等待到期，已经发出的请求继续运行。首次派单若需记录持久化意图，`wait_ms = 0` 时只尝试立即取得写入权限，写入本身最多等待 2 秒，写入失败不会发送上游请求。
- **非 Claude 组**保持 `max_concurrent = 0` 与 `rotation_enabled = false`。不按账号动态调节，不借用 Claude 轮换名额。全局入口、连接、模型权限、上游限流和共享资源保护继续生效。`shared.reserved_claude_streams` 和 `reserved_claude_requests` 默认 0。若为 Claude 预留专用容量，须分别低于 `upstream.pool.stream_max_connections` 和 `server.max_concurrent_requests`，给其它请求保留可用名额。全局请求上限自适应降低时，实际预留会随之缩小，至少保留一个共享入口。

### 3.1 号池较小时怎样缩短班次

先算出至少需要几组人。组数是 `1 + ceil((轮休分钟 + 排空预算分钟 + 提前准备分钟) / 工作分钟)`，最少两组。扣除应急预留后，用剩余身份数除以组数，向下取整，再应用 `max_size` 和实际型号、权限及交接约束。预留数最多为库存减二，两个账号仍可安排一人当班、一人接替。

|可直接校验的配置|工作 / 轮休|错峰间隔|排空 / 准备 / 临班|起步人数 / 常规名额|常态最低同型号身份数|
|---|---:|---:|---:|---:|---:|
|[当前默认，约 50 路在途](examples/kiro-scheduling-default.toml)|60 / 30 分钟|10 分钟|15 / 5 / 5 分钟|32 / 64|72|
|[严格小池，约 8 路在途](examples/kiro-scheduling-small.toml)|30 / 10 分钟|5 分钟|5 / 2 / 2 分钟|5 / 10|12|
|[严格短班，约 50 路在途](examples/kiro-scheduling-short.toml)|60 / 30 分钟|10 分钟|15 / 5 / 5 分钟|32 / 64|72|
|[旧版严格长班，约 50 路在途](examples/kiro-scheduling.toml)|180 / 150 分钟|30 分钟|15 / 5 / 5 分钟|32 / 64|72|
|[严格预热到 100 路在途](examples/kiro-scheduling-peak.toml)|60 / 30 分钟|10 分钟|15 / 5 / 5 分钟|50 / 100|112|

这些示例均从观察模式启动。第一份使用当前默认的 `adaptive`，后四份显式保留原有 `strict` 行为。严格短班与当前默认的时间相同，库存不足时只有默认示例允许应急扩容。只想缩短班次时，调整 `active_minutes`、`rest_minutes`、`batch_interval_minutes`，核对准备、临班和排空时间，保留原服务、访问控制和已批准的分流规则。

```sh
crosslane --json config validate docs/examples/kiro-scheduling-small.toml | jq '
  .schedule | {rotation_groups, minimum_inventory, requested_minimum_inventory,
               initial_requested, initial_size, required_slots, initial_slots,
               initial_burst_ceiling, request_limit, stream_limit, warnings}'
crosslane config validate docs/examples/kiro-scheduling-short.toml
crosslane config validate docs/examples/kiro-scheduling-peak.toml
```

- 将工作和轮休都设为 30 分钟并保留默认排空和准备时间时，需要三组。120 个同质身份的常态在岗上限会从 54 人降到 36 人。错峰间隔须整除工作时长，准备和临班窗口均须短于班长。
- 排空预算只用于预测。旧流跨过交接点就继续占用，最后一条流结束后才开始完整轮休。缩短配置也不会提前结束已经开始的轮休。两人轮换没有额外后备，长流、临时停用或核验失败都可能造成空档。
- 只有一个兼容身份时，严格轮换无法持续开新班，原先健康在岗的账号可以服务到原截止时间。默认应急策略允许单人开班和有限延期，到期仍须轮休。只有某个型号稀缺时，按该型号检查接班人。不会自动让其它型号或未获授权的 GPT 接管。
- 离线预览中，`minimum_inventory` 对应受 `max_size` 限制后的起步人数，`requested_minimum_inventory` 对应原始需求人数。先看 `warnings`，若有 `max_size_clipped` 或 `insufficient_initial_slots`，即使库存达到起步人数的最低要求，常规名额仍可能不足。按比例或冻结模式还需要在线班表。不要只为通过启用校验而下调实际需求。

### 3.2 区分每秒 100 个请求和 100 路在途

按同一实例、同一型号和同一测量窗口看实际在途、等待和拒绝。网关收到 100 QPS 时，如果 Claude 实际在途仍是 50 路，参考 50 路配置。只有在持续、稳定且全部进入该模型的前提下，才可以用成功吞吐乘平均占用时间核对在途。以每次占用 18 秒为例，在途稳定在 50 路时，同一批长请求平均每秒约完成 2.78 次。若要持续每秒启动并完成 100 次同样的生成，平均约需 1,800 路在途。网关的总请求数不能直接用于这一步换算。

- **50 路在途时可用默认班次。** 保留 `baseline_concurrency = 50`、`prewarm_concurrency = 0` 和[当前默认示例](examples/kiro-scheduling-default.toml)的 60 分钟当班、30 分钟轮休、每 10 分钟换一批。按每号 2 路起步，常态满足 80% 利用率目标需要至少 72 个同型号身份。
- **慢请求会跨批次叠加。** 假设每 18 秒同时到达 50 个请求，其中 40 个占用 10 秒、10 个占用 50 秒。平均仍为 18 秒，但第三批到达时还有前两批各 10 个未结束，瞬时需求达 70 路。若经常观察到这类重叠，可在高峰前把 `prewarm_concurrency` 调到 80，起步 40 人、每人 2 路，至少需要 89 个同型号身份。预热过高会占用轮换库存，低峰时可恢复为 0。
- **先核对实例上限。** 网关请求上限默认 500，Kiro 生成连接上限默认 256。其它服务和原生 GPT 也会占用。离线校验出现 `request_limit_below_plan`、`stream_limit_below_plan` 时，账号计划已超过对应配置能提供的名额。自适应收紧、网络及服务商限流还会降低实际吞吐。
- **估算 18 秒长请求的容量。** 120 个同型号身份按两组轮换并保留应急库存，常态最多 54 人在岗。即使全员均获准第 3 路，162 路的理论吞吐上界约为每秒 9 次。全员持续满载不适合作为规划基线。缩短轮休不能把同一批账号扩到每秒 100 次。
- 偶发 100 路同时到达时，[预热配置](examples/kiro-scheduling-peak.toml)的 `prewarm_concurrency = 100` 使 50 人每人 2 路。预热是名额下限，不能再额外加上默认的 16 个借用名额。若 120 人都兼容，可设置 `prewarm_concurrency = 108`，为临近 100 路的短峰留出 8 路余量。热更新后先确认 `on_duty`、`ordinary_slots` 和下一班的覆盖，再引入高峰。
- 持续 100 路并保留 20% 余量，需要 125 个普通名额。按每人 2 路、两组交替和 10% 预留计算，至少需要 63 人在岗、140 个同质身份，且 `max_size` 至少 63 或设为 0。120 个身份的两组常规上限是 54 人、每人 2 路共 108 个名额。自动升档受健康和负载保护约束，无法保证第三路。
- 若有业务授权且已实测备用目标，可在分流规则的 `partial.triggers` 加入 `"demand_spike"` 并核实 `partial.mode`、可转请求类型、份额、并发及目标的启动速率。默认示例关闭分流。即使开启，`start_burst = 50` 也仅表示短时余额，`starts_per_second = 5` 长期只能补充每秒 5 个启动名额。多条规则共用同一目标预算。原生 GPT 没有动态单号上限。

### 3.3 每批 50 个请求恰好赶上上一批结束

每 18 秒同时到达 50 个请求，即使上游恰好生成 18 秒，上一批仍可能在接收响应、归还连接。32 个在岗账号、每号 2 路共有 64 个常规名额。若上一批 50 路全未释放，新一批可立即用 14 路，还差 36 个等待位置。默认队列只有 10 个位置，临时第三路也受借用条件限制。

若确认高峰只重叠几十毫秒，可先试着将 `[pool.untagged.claude.queue]` 下的 `capacity` 调到 40，保留原等待时间和每号上限。这样可以单独测出增加等待位置的效果。对每号最多 2 路有要求时，使用 `adaptive.mode = "manual"` 和 `manual_limit = 2`。同时看排队 P95、503 占比、连接余量和内存使用。其它服务及转入请求也会占用等待位置。

增大队列只适用于短暂重叠。若请求长期积压，增加等待位置会让更多人等到超时。调低 `wait_ms` 前还需核对凭据刷新、重试退避和本地写入耗时，这些操作与排队共用同一预算。

### 3.4 额度集中耗尽和小库存应急轮换

启用轮换后，默认使用 `shortage_policy = "adaptive"`。显式设置 `shortage_policy = "strict"` 的实例按常态库存上限排班，不触发应急扩容、缩短轮休或延期交班。两种策略下，已确认额度耗尽或进入低额度保护的账号立即让出席位。交给新账号的班次按当前库存重排，已经发出的请求可以完成，轮休从最后一个请求结束开始。普通刷新和暂时冷却仍沿用 `pause_recheck_seconds`。账号有 Claude 目录但额度不足时，不会因此变成非 Claude 账号。

以下为基础应急参数的默认值，需使用 `scheduling_schema >= 3`。在现有表内调整，保留原有 `mode`、`scope`、`tags`、服务和 Key。旧表名使用 `[pool.untagged.rotation]`。短格式也可将三项直接写在 `[pool.scheduling]`，同一项只写一次。

```toml
[pool.scheduling.rotation]
shortage_policy = "adaptive"
emergency_active_ratio = 0.80
emergency_rest_minutes = 15
```

常规轮换人数无法达到当前计划时，先动用预留，再按实际在途和保底需求扩大在岗人数。默认优先连续服务，将库存的 80% 四舍五入，与库存的 90% 向下取整比较，取较大值作为应急人数上限。有可用身份时至少允许一个位置。实际安排仍受需求、固定或比例人数、`max_size` 和可用库存约束。同一身份在各 Tag 下共享并发、排空和轮休，各服务仍按原有账号授权接单。非 Claude 组不参与这套扩容。

**应急上岗**指提前让符合条件的待命 Claude 账号接单。它会减少下一班的备用人数，缩短新轮休也可能提高每个账号一天内的累计工作时间和额度消耗。应急上岗本身不会提高单号并发。自动模式仍有独立的升档与借用条件，严格要求每号最多两路时使用手动上限。

下表按默认 50 路 Claude 在途、每账号 2 路、同一型号和授权范围、无其他占用和旧轮休估算。缺口按不借用第 3 路计算。最后一列表示在该库存和需求下，新进入轮休的账号需休息多久。

|可轮换身份|严格上限|应急上岗目标|应急常规并发|50 路缺口|新轮休分钟|
|---:|---:|---:|---:|---:|---:|
|60|27|30|60|0|15|
|40|18|25|50|0|13|
|20|9|18|36|14|8|
|15|6|13|26|24|5|
|10|4|9|18|32|5|
|5|2|4|8|42|5|
|2|1|2|4|46|5|
|1|0|1|2|48|5|
|0|0|0|0|50|—|

- 应急新席位错开到期时间，单号并发上限保持原值。新轮休默认按缺口在 5 到 15 分钟间调整，已经开始的轮休不会提前结束。若幸存账号同批到期，调度器会尽量安排一个不影响已有模型和服务覆盖的空闲账号提前轮休。
- 启用 `adaptive` 后，可信目录中 Claude 全部消失或所有 Claude 型号均被明确拒绝时，该账号退出可用库存。健康替补可以立即补位，原账号仍受目录确认、型号验证和轮休约束。只丢失一个型号时，仍可服务其余可用的 Claude 型号。临近交接时，若全池或某个有请求的服务已无对应当班账号，可重新核验并提前启动合规替补的下一班，避免替补只工作片刻就轮休。
- 应急人数是短期目标。只有一个账号时允许开班，到期仍需休息。两人同时上岗时，其中一人轮休会丢失一半容量。长流、没有健康替补或全部幸存者都忙时，仍可能出现空档。关注 `rotation.available`、`ordinary_slots` 和 `rotation.first_gap_ms`。
- 先补已核验且没有轮休义务的身份，优先满足当前需求。常规库存和可接班人数持续足够 `claude.inventory_stable_seconds`（默认 120 秒）后退出应急，期间再次短缺会重新计时。`hold` 暂停应急扩容。改回 `strict` 后已有请求继续完成，健康班次按原截止时间交接。
- 启用应急策略后，从观察热切换至执行允许以至少一个已核验可接单的 Claude 身份降级启动。即便已启动，`rotation.covered = false` 仍提示计划覆盖不足。纯 GPT 的空组启动须另行授权。仅开启应急轮换不会更改请求模型。

### 3.5 没有替补时的有限延期

`prefer_continuity` 和 `allow_shift_extension` 默认都开启，在 `adaptive` 下可分别设为 `false`。若需完全关闭应急轮换，设置 `shortage_policy = "strict"`。将需要的字段并入已有的 `[pool.scheduling]`、`[pool.scheduling.rotation]` 或 `[pool.untagged.rotation]`，同一字段只写一次。保留原来的服务、标签、Key 和分流配置。

```toml
shortage_policy = "adaptive"
prefer_continuity = true
min_emergency_rest_minutes = 5
allow_shift_extension = true
max_shift_extension_minutes = 15
```

**优先连续服务**。默认 `prefer_continuity = true` 时，新轮休在应急时长和配置的下限间调整。计划人数超出可排上限越多，轮休越短。没有多余库存或缺口达到一整班时取下限。下限不会反向延长原来更短的轮休，已开始的轮休保持原截止时间。

例如有 10 个健康、授权和模型均相同的 Claude 身份，保底 50 路、每号常规 2 路。默认可排 9 人，常规 18 路，剩余 32 路仍需其他容量。单独关闭 `prefer_continuity` 后，按 0.80 的应急比例可排 8 人，新轮休取常规与应急时长的较小值，即 15 分钟。只有 1 人时即使延期也必须轮休。实际可用名额会受长请求、恢复探测和服务授权影响。

**有限延期**。默认 `allow_shift_extension = true` 时，原定交班时没有合格的空闲替补，健康且仍需保留的账号可延一次，默认最多 15 分钟。调度器按服务和模型核对替补，合格替补出现后在下一次调度检查时提前交接。同一身份跨 Tag 共享截止时间、并发和轮休，原有服务与 Key 的授权仍逐请求检查。

- 延期从原定交班时刻算起。`max_shift_extension_minutes` 允许 1–30 分钟，实际最多一个当班周期。已授予的截止时间只可提前，热更新、重启或反复缺号都不会续期。同批到期且轮休时间足够时，尽量错开结束时间，避免所有账号同时下岗。
- 连续热更新时，即使两次修改间没有请求，已延期账号也会保留期间更早的截止时间和更小的并发上限。主动续期时，旧 Token 仍有效且未被拒的健康账号可在原限制内接单。过期、被拒或不可用的账号不能接单，也不能替其他账号交班。刷新完成后最多使用原先剩余的延期时间。
- 套餐变更后可用 `crosslane account refresh --provider kiro --all --status-only` 同步额度、订阅和模型。解除额度耗尽需要同一身份的新额度证明，开启动态发现的 OAuth 账号还需核实模型。已产生的轮休、其他健康限制、Tag 服务范围和模型恢复确认仍然生效。只有[更新 Token](startup-and-debugging.zh-CN.md#套餐变更与批量刷新)时才需要使用普通刷新命令。
- 自动并发回到常规下限，手动并发受原上限和最新配置中较小值约束。延期期间禁止升档和新增借用。延期名额可接单，但不计入自动回切所需的稳定容量。已发送的请求继续执行，最终截止时停止接新请求，未发送的预留失效，排空后开始完整轮休。额度不足、失去资格、关闭延期、改为 `strict` 或进入 `hold` 都会结束当前延期。
- 只有一个账号、长流未排空或全员轮休时，服务仍可能出现空档。延期不会授权改模。要接管容量缺口，另行配置允许的目标和 `capacity_shortage` 规则，零在岗时还要核对 `allow_zero_on_duty`。未获授权或目标也不可用时，沿用原来的有限等待和失败处理。
- 用 `crosslane pool scheduling status` 查看延期人数和最早截止时间。JSON 中 `rotation.extended`、`earliest_extension_end_ms`、`last_holder_at_risk_ms` 分别表示延期人数、最早延期截止时间和无替补时最后一个可接单账号的当前截止时间。账号行包含 `extended`、`original_deadline_ms` 和 `deadline_ms`。已订阅 `pool-scheduling` 的告警通道会报告延期，以及最后一个账号临近交班且无合适替补的风险。

## 4. 指定非 Claude 组的模型

下面是完整示例中直接路由的部分。先把 `svc_example`、`ak_example` 换成现有的服务 ID 和已绑定的 Key ID。Key 的模型权限须同时覆盖客户端请求名及实际目标。

```toml
[[model_mapping]]
name = "sol-non-claude"
enabled = true
type = "alias"
providers = ["kiro"]
service_ids = ["svc_example"]
api_key_ids = ["ak_example"]
source_models = ["kiro-fast"]
target_models = ["gpt-5.6-sol"]
target_account_group = "non_claude"
```

客户端指定 `kiro-fast` 后，只能使用非 Claude 组中实际支持 `gpt-5.6-sol` 的账号。即使 Claude 组也有 GPT，该别名也不会借用它。需要将客户端直接请求的 `gpt-5.6-sol` 同样限定到该组时，可在这个映射的 `source_models` 中加入该 ID。

```sh
crosslane model-map list
crosslane model-map test kiro-fast --provider kiro --service svc_example --api-key ak_example
crosslane model resolve kiro-fast --provider kiro --service svc_example --api-key ak_example
crosslane --json model-map test claude-opus-5 --provider kiro --service svc_example --api-key ak_example
```

`model-map test` 使用当前目录和权限做只读预览，不发起推理。带条件规则的预览假设请求符合无状态短文本条件，不能保证实际请求也会转入。对有服务或 Key 条件的规则，请带上这两个参数。直接路由也支持 `loadbalance`，只在可用且权重大于零的目标中抽取。**只有这个别名时，Claude 请求不会自动改走 GPT。**

## 5. 自定义分流规则与预算

需要限制具体服务和 Key、改用其他触发条件时，再配置本节的手写规则。完整示例将目标转入预算、命名映射和条件规则分开配置。手写的 `claude.failover` 规则只接受逐一批准的具体 Claude ID。`source_models = ["claude*"]` 用于上面的 `[pool.capacity_failover]` 默认策略。每条手写规则引用同一实例内单目标、非 Claude 组的 GPT 别名或替换规则。避免用其它映射覆盖源型号或目标。原有的 `untagged_only = true` 始终限制来源和目标，使用 `scope = "all"` 也不会解除。若要让有标签账号参与你批准的分流，需使服务授权范围与调度范围匹配，并核对规则中的 `untagged_only`。仅选有标签账号时，`untagged_only = true` 与所选范围没有交集。若服务混入未调度的账号，不会根据部分范围的目录推断整组缺失。

短格式下，`fallback_model = "gpt-5.6-sol"` 相当于为这个 GPT 型号设置一份默认转入预算。`failover = "adaptive"` 或 `"overflow"` 设置已授权规则的部分分流策略，未单独填写触发条件时使用成员损失与持续高负载。只有预设和预算时不发生改模，`config validate` 和 `pool scheduling status` 会提示缺少分流规则。还需按完整示例配置命名映射、服务、Key、具体源模型与质量验收。`failover = "off"` 关闭包括整组缺失在内的自动分流。`failover = "observe"` 不能与整组自动切换同时使用。

**先核实可转的请求。** 默认只允许单轮无状态纯文本。Claude Code 客户端工具和多轮历史可按第 5.2 节单独开启。已提交的请求不会在中途切换模型。两侧都不可用时，客户端可能收到明确的不可用或过载响应。

**严格指定原模型。** 客户端可带 `X-Crosslane-Require-Original-Model: true`。在 `enforce` 和 `hold` 下，Kiro 只接受同一型号的等价写法，例如 `claude-sonnet-4-6` 和 `claude-sonnet-4.6`。这也适用于带标签账号、按组映射、跨 provider 映射和重试。命中的映射如果只允许其他型号，或原型号的权重为零，请求会在发包前返回 `model_not_available`。使用 `kiro-fast` 这类指向不同模型名的自定义别名时，请省略该请求头。

**客户端和上游的模型名。** 对外返回的模型名沿用客户端请求名。核对是否发生分流时，查看上游请求日志里的 `kiro_model`、账号 ID 与调度统计。模型名能否出现在列表中、是否符合改模授权、最终能否完成生成是三项独立检查。确认窗口内、原模型已不能执行且暂无获批备用路径时，可能返回 503。此时不会按猜测提前改模。

**Claude 消失后要等多久。** 以下估算假设已经启用并授权 `when = "claude_group_empty"`，动态发现正常，目标型号、请求类型和转入预算均符合条件。扫描间隔从上一轮开始时计算。表中列出复核要求，实际等待还包括逐个查询目录的时间。

| 情况 | 默认节奏 |
|---|---|
| 只有部分账号失去 Claude | 首次可信缺失后暂停这些账号，其他可用 Claude 账号仍可服务。部分分流须另有授权并满足相应触发条件。 |
| 整组失去 Claude，另有已就绪的非 Claude 账号 | 默认每 5 秒扫描一次。确认整组缺失的两轮扫描之间至少间隔 1 秒，从前一轮结束算到后一轮开始。两轮都能证明整组缺失后，符合条件的新请求可转给 GPT。 |
| GPT 也只能靠原 Claude 账号提供 | 整组复查和每个账号的转组确认并行。后一次查询要在首次可信缺失完成至少 2 秒后开始。至少一个账号通过复核、支持目标且无需排空或轮休后才可转入。 |

**从失去 Claude 到首次收到 GPT 回复。** 对 120 个单页目录，按默认目录限速和并发估算，一轮扫描约需 2 秒。若一轮刚结束就失去 Claude，约第 5 秒完成首次缺失扫描，至少再等 1 秒才会加急复查，约第 8 秒可完成整组确认。10 秒内收到首个 GPT 成功响应是本地模拟上游的测试目标。真实耗时还包括等待下一个合规请求、网络往返和 GPT 生成时间。

扫描中途掉号时，若同一服务范围内仍有 Claude，但待确认的原 Claude 身份数达到 `claude.incident.loss_identities`（默认 2），且目录完整、无账号退避，后台可提前复查该范围。混合扫描不会计入整组缺失证明。加急复查覆盖全部托管账号时，下一轮常规扫描从本次复查的开始时间计算，避免紧接着重复扫描。

加急复查只覆盖部分托管账号时，若下一轮常规扫描即将开始，调度器会留出两轮之间至少 1 秒的最短间隔，并保留其他服务的完整扫描。全量缓存刷新到期时仍按原期限执行。自动分流中，若仅一个已用过的具体 Claude 型号消失，调度器也会根据该型号已有的第一轮完整证据安排复查。其他 Claude 型号仍可继续服务。

请求仍使用原有等待预算，确认前无可用目标时可能返回 503，已发送的请求不会重放。单轮超过 `max_round_seconds`（默认 60 秒）、目录不完整、上游退避、账号恢复或授权变化都可能延后或阻止切换。所有目标都在轮休或排空时也需等待可用账号。可用 `crosslane account refresh --provider kiro --all --status-only` 提前检查目录，手动查询不能代替整组复查。

**已有配置如何提速。** 运行 `crosslane pool scheduling status` 查看目录刷新间隔和转组最短间隔。显式填写的旧值（例如 30 秒和每秒 12 页）会保留。用 `crosslane config edit pool` 在现有的 `[pool.scheduling.catalog]` 或 `[pool.untagged.catalog]` 下修改对应字段，保留原有授权。下例使用短配置表名。

```toml
[pool.scheduling.catalog]
refresh_seconds = 5
confirmation_interval_seconds = 2
absence_confirmations = 2
# 显式配置此项需要 scheduling_schema >= 5
max_requests_per_second = 80
```

自动容量分流在已有的 `[pool.capacity_failover]` 中设置 `absence_recheck_seconds = 1`。手写策略在对应的 `[[pool.scheduling.claude.failover]]` 或 `[[pool.untagged.claude.failover]]` 规则中设置同一字段。保留原有的服务、Key、模型范围及开关。

缩短间隔会更快响应短暂的目录变化。已按相同次数、更长间隔完成确认的账号继续沿用有效结果。调长间隔需要满足新的复核要求。单改这些字段不会开启自动分流。调度范围外的账号默认仍每 5 分钟随全量扫描更新，缓存有效期、告警检查或账号变更可提前触发。

**目录限速与批量刷新**

- 配置调度后，单个 daemon 的 `ListAvailableModels` 请求共用一个时钟，默认上限为每秒 80 次，可设为 1～1000。每一页、切换端点后的查询、手动刷新、定时扫描和加急复查都占用额度。托管账号最多并行查询 20 个目录。生成、Token 刷新和套餐用量查询各自沿用原来的限制。多个 daemon 独立计数。
- 单个账号的一次目录查询中，所有分页和端点共用 15 秒网络与连接槽等待时间。本地排队等候限速放行另计，累计最多 60 秒。整组证据的 `max_round_seconds` 仍按实际经过时间检查。
- 定时全量扫描同时包含托管和非托管账号时，先更新托管账号，非托管账号在后台逐个刷新。两者共用目录限速。账号或策略变更后会取消旧的后台任务，已失效的结果不能覆盖新目录。
- 120 个单页目录每 5 秒刷新一次，常规平均每秒 24 次。缺失复核、分页和批量任务会增加工作量，可能导致接管耗时超过 10 秒。每秒 80 次是本地上限，Kiro 仍可能返回 429。托管账号遵守自身的 `Retry-After` 和失败退避。10 秒内有不同账号被限流时，全局速率减半，10 秒内最多减半一次，最低每秒 1 次。连续 30 秒没有再被限流且有目录查询成功，每次恢复每秒 1 次，直到配置上限。
- 用 `crosslane pool scheduling status` 对比当前限速和配置上限。若长期降速，检查上游限流和分页情况。以 120 个单页目录为例，降至每秒 1 次时需要约 2 分钟才能扫完，超过默认的 `max_round_seconds = 60`，这轮不能证明整组缺失。调低请求上限或增大扫描间隔能减轻上游压力，也会延长切换时间。
- 定时任务和批量任务重叠时，同一托管账号、凭证、套餐及配置下的一次查询可由双方使用，只计一次确认。批量任务排队期间完成的可信刷新可供该批次使用。新命令仍会重新查询。套餐变化或额度恢复需要重新核验。
- Claude 反复出现时，只有最近一次连续恢复期间新发出的成功请求能作为回切依据。恢复初期按具体型号共享试放名额，反复掉号触发退避。默认稳定观察期为 120 秒。首次恢复开启的过渡窗口默认为 300 秒，不会因反复波动而延长。

**再核准目标。** 不要直接使用示例时限或费用比。按业务类别验证真实目标的首个有效输出、最长无进展时长、完整生成时限、成功率和费用，填写规则的 `quality` 表。只有完成验收后才设 `accepted = true`。其中 `cost_ratio` 是已核准的目标与源价格比上界，不能超过 `1 + partial.max_extra_cost_ratio`。已知最新倍率高于核准上界会阻止改模。缺少实时报价时仍依赖配置中的批准，需自行保证该批准有效。

流式和非流式调用都检查完整生成时限 `max_duration_ms`。流式还检查首个有效输出时限 `max_ttft_ms` 及最长无进展时长 `max_idle_ms`。例如完整调用平均占用 18 秒，不能据此把首字时限也设为 18 秒。分别采集三项指标再确定目标。

**确认低流量下也有恢复依据。** `accepted = true` 只提供第一个质量观察窗口的初始依据。示例的 `quality_window_seconds = 300`、`min_quality_samples = 100` 表示按同类请求核对最近 5 分钟的质量。主动增加分流要求源和目标都有足够可比样本。窗口过期后若目标样本不足，近期可比的原生 GPT 成功记录，或事故前明确批准的 `allow_recovery_probe`，可以在仍满足硬性条件时支持一笔真实补缺请求试放。两者均无时可能停止自动转入，即使账号目录仍显示 GPT。系统不会额外复制用户请求来收集样本。

**最后分阶段放量。** 直接在[示例文件](examples/kiro-scheduling.toml)对应表内修改，保留其它限制。下表各行均假设顶层已执行、规则 `enabled = true` 且目标、权限、质量、费用和可用预算都已核实。

|目标|规则 `when`|规则 `partial.mode`|效果|
|---|---|---|---|
|观察部分故障|`never`|`observe`|不执行自动改模|
|只补实际缺口|`never`|`overflow`|命中触发条件且未获原模型名额时，只在批准范围内补缺|
|同时支持整组消失|`claude_group_empty`|`overflow`|整组缺失时允许按独立授权转入，部分故障仍按补缺策略|
|保护持续高负载|`claude_group_empty`|`adaptive`|有足够同类质量样本且目标健康时，逐步增加或撤回额外分流|
|只支持整组消失|`claude_group_empty`|`off`|部分故障不转入，整组缺失仍可执行|

- `partial.triggers` 示例使用 `member_loss` 和 `sustained_load`。如需允许纯需求突增导致的补缺，另加 `demand_spike`。示例 `max_share = 0.50` 和 `max_inflight = 25` 为部分分流的限制，实际可转量还要扣除不可改模、已在转入和目标压力。50 路需求、仅剩 18 名可互换 Claude 成员且每人 2 个常规名额时，忽略临时额度，缺口约为 14 路。最多争取补这 14 路，无法保证全部成功。
- 小池固定人数的例子。24 个同型号 Claude 身份，按 30 分钟当班、10 分钟轮休、5 分钟排空、2 分钟准备和 10% 预留，可设 `size_mode = "fixed"`、`fixed_size = 10`。10 人每人 2 路常规容量共 20 路。若能全部借到第 3 路，50 路同时到达还需要转入 20 路。若不借用，需要转入 30 路，此时示例的 25 路上限会留下缺口。固定人数的覆盖检查核对 10 人的排班和交接，切换前还要核对严格要求 Claude 的在途峰值。
- `[[pool.untagged.transfer_target]]` 按真实 GPT 目标共享预算。示例最多 50 路在途、每秒补充 5 个启动令牌、最大突发 50。整组、部分、过渡和重试都要受目标保护。原生 GPT 不消耗转入预算，仍竞争共享连接。调高启动速率只影响之后的补充速度，过去的空闲时间仍按原速率计算。目标容量不足时相应调低 `max_inflight`、`starts_per_second` 和 `start_burst`。
- **仅使用 `member_loss`，所有当班账号都无法使用 Opus 时**，即使设置 `allow_zero_on_duty = true`，仍需原服务范围内有可核实的同型号大池账号，并能证明属于局部缺班。如果所有人都失去 Opus 但仍有 Sonnet，既不符合这项例外，也不符合整组缺失。此时明确返回不可用，不能自动把 Opus 请求转到 GPT。
- **整组缺失**要求服务和 Key 的完整授权范围有独立、有效的目录证据。示例要求两轮之间至少间隔 1 秒，单轮最多 60 秒。调度范围内的目录默认每 5 秒刷新。`pool.untagged.catalog.max_stale_seconds` 同时限制目录和整组缺失证明的有效期，上限为 900 秒。若已配置更大的值，请先调低，并确保刷新间隔和多轮确认时间能落在有效期内。单型号消失、小池全满、全在轮休、目录过期都不能触发整组接管。曾经有 Claude 的身份退出保护组还需要单独的连续确认。
- **恢复与再次掉号**按具体型号及真实容量判断。恢复先限制试放，逐步增加已验证的名额。示例稳定期 120 秒，首次恢复后过渡期最多 300 秒。过渡期不会因反复波动无限续期。GPT 也出现故障或变慢时，目标可被暂停，恢复后按受限试放和退避逐步重新开放。
- `allow_empty_start`、`allow_recovery_probe`、`partial.allow_zero_on_duty`、`partial.resume_after_full`、`partial.safe_on_hold` 默认都关闭。分别控制从未观察到 Claude 的启动、缺少近期样本时用单笔真实合格请求验证、局部无人当班时补缺、整组恢复过渡期后按事先及当前授权继续补缺，以及冻结期间允许补缺。不要为了消除告警一次开启所有例外。

### 5.1 按当前服务的容量缺口分流

`capacity_shortage` 是独立的可选触发条件，需要 `scheduling_schema >= 3`。它适用于账号额度不足、正在轮休、其它服务占满共享账号或当前在途超出可用名额的情况。仅配置 `claude_group_empty` 不会在额度耗尽时接管。应急轮换与此触发条件可以分别启用。

内置策略已经使用 `capacity_shortage`。手写规则可参考[完整示例](examples/kiro-scheduling.toml)，沿用文件已有的 `pool.scheduling` 或 `pool.untagged` 表名。按实际服务和 Key 填写 ID，复用已配置的目标预算及映射。已有非空内联数组时在原处合并，避免重复定义。

在**已有且获批**的具体 Claude → GPT 规则的 `partial` 表内合并这些字段。若已有其它触发条件，按需保留它们。使用顶层 `failover = "overflow"` 或 `"adaptive"` 简写时省略下面的 `mode`。

```toml
[pool.scheduling.claude.failover.partial]
mode = "overflow"
triggers = ["capacity_shortage"]
allow_zero_on_duty = true
max_share = 1.0
max_inflight = 50
```

- 仅在当前服务和 Key 的授权范围内核实具体源型号与 GPT 目标。新增账号目录待核实时不提供容量，但同范围内已核实的源和目标可继续补缺。确认额度耗尽的账号仍可证明源型号存在。封禁、凭据被拒、型号被禁用或仍需试探的账号不能单独授权改模。若所有 Claude 目录均已消失，按整组缺失规则处理。
- 当普通名额为零时还需显式开启 `allow_zero_on_duty`。优先使用原模型可用席位，缺口受规则占比、在途上限、目标共享预算、启动速率和质量保护共同约束。占比上限按需求乘比例向下取整，单个请求遇到小于 1 的比例上限时不会转入。要求原模型或未获授权的请求仍使用原模型。
- 分流的来源恢复、权限撤销或 Tag 变更时，发送前重新检查。已发请求不会重放。若配置整组接管后继续补缺，`resume_after_full = true`、相应触发条件和请求类型必须在接管前和当前都获准，仍需原模型真实成功、稳定回升和新到达的请求。仅恢复目录无法解除保护。
- 已转入的请求遇到普通 HTTP 408、500、502、504 等临时故障，或 HTTP 200 的事件流明确报告内部错误、生成以 `ERROR` 或 `FAILED` 结束时，暂停相应 GPT 身份对该目标的转入，至少等待初始退避时间，并尊重更长的 `Retry-After`。这项退避不单独封停原生 GPT 请求。明确的模型、区域、限流、凭据或额度错误仍按各自范围处理。
- 目标减员后，剩余账号共享一个转入试放名额，已有转入仍计入占用。没有可用目标或试放失败时暂停转入。同一账号的多个失败响应取最晚的退避截止时间。即使恢复试放后或临时移除目标期间才收到 `Retry-After`，重新分流时也会遵守该期限。账号级退避不会延长其它健康账号的等待时间。
- Claude 已满且 GPT 也无法接单时，队列默认最多 10 个等待位置，默认每 200 毫秒复查，累计等待预算 2 秒。同一请求复查、重新选路不会获得新的预算。明确没有机会在预算内接单时可提前返回不可用。队列满、超时或两边均不可用时，客户端可能收到 503。客户端重新发起的独立请求有自己的预算。

### 5.2 Claude Code 客户端工具和多轮历史

升级 CLI 和 daemon 至支持 `scheduling_schema >= 6` 的版本。沿用第 5.1 节中的服务、Key、具体 Claude 型号、非 Claude 目标映射和转入预算。在已有规则的 `partial` 表内合并以下字段。使用旧表名的配置沿用 `pool.untagged`。

```toml
[pool.scheduling.claude.failover.partial]
mode = "overflow"
triggers = ["capacity_shortage"]
request_classes = ["stateless_text", "claude_code"]
```

- 手写规则默认只允许 `["stateless_text"]`。只写 `["claude_code"]` 时，仅允许下面的 Claude Code 请求补缺。启用前请在目标模型上验证真实工具调用、长上下文、流式返回和费用，再核准 `quality`。历史和工具定义会随请求发送到目标账号。该类型按请求大小及是否流式单独统计质量，低流量时注意上文的质量窗口和试放条件。
- 适用于 Kiro 的 `/v1/messages`。通过 Claude Code 客户端标识或 `metadata.user_id` 中的设备或会话信息识别客户端。请求可声明客户端工具，或自带含有 `assistant` 消息的多轮历史。连续的 `user` 消息按一轮处理。支持配对的 `tool_use` 和 `tool_result`、并行工具结果、客户端 ToolSearch 引用和会话标识。工具仍由客户端执行。
- 只有授权范围内同型号 Claude 的普通名额和可用突发名额都用尽、存在实际缺口时才转入。手写规则中，整组消失或主动减压不会单独触发此类分流。内置策略也允许在确认整组缺失后接管符合条件的 Claude Code 请求。Claude 恢复后，下一次请求可直接回到 Claude。发送后的故障不会导致网关重放这次调用。
- 请求指定原模型、引用服务端状态、包含托管工具、由服务端代码执行发起的工具调用、图片、文档、未配对的调用或需要压缩历史时，保留原模型路径。目标容纳不下上下文、请求的 `max_tokens` 超限，或仅在转换到目标模型后超过请求体字节上限时，发送前退回原模型。仍无名额时适用原有排队和超时规则。
- `/v1/messages/count_tokens` 按当时的可用容量预览模型，在本地估算输入，不预占账号。若备用模型的输入窗口、输出上限或请求体字节预算不足，则按原模型重新计数。实际生成时重新检查容量和上下文窗口。

## 6. 看运行指标与告警

`crosslane pool scheduling status` 会显示应急轮换和恢复观察。JSON 的 `rotation.strict_ceiling`、`emergency`、`inventory_recovering`、`effective_rest_minutes` 分别表示严格上限、是否应急、是否观察恢复和新轮休时长。服务侧用 `crosslane pool list --service <ID> --group claude --model claude-opus-5` 复核可用范围。

`pool-scheduling` 可通知应急轮换开始与解除、零容量、换班缺口、主备容量不足和预计额度不足 6 小时。额度时间按实例内去重的可轮换 Claude 身份汇总，使用近期上游额度快照，扣除保护额度。每个身份至少需要相隔 60 秒的两次有效观测。快照过期、账期或上限变化、消耗回退及新增身份样本不足时暂停估算。时间预估只用于告警，不改变账号资格或改模权限。


```sh
crosslane --json pool --provider kiro --model claude-opus-5 | jq '
  .schedule | {mode, storage_error, qps, managed_inflight, oldest_wait_ms, rotation, shared, failover, metrics: .metrics.overall}'

crosslane --json pool --provider kiro --model claude-opus-5 | jq '
  .schedule.accounts[] | select(.group != "claude") |
  {account_id, group, catalog, catalog_source, reason, valid_until_ms}'

crosslane --json pool --provider kiro --model claude-opus-5 | jq '
  .schedule.metrics.by_route[] |
  {labels, counts:.metrics.counts, waiting:.metrics.queued_wait, ttft:.metrics.ttft}'
```

|从 `.schedule` 开始|如何读|
|---|---|
|`accounts`|账号阶段、可信目录、具体型号的资格、在途、已发、普通名额、持续高负载与轮休截止。未知组须先排查目录。|
|`managed_inflight`|当前由调度器托管、已发送且未结束的调用。`total` 等于 `claude`、`non_claude` 和 `ungrouped` 之和。`transferred` 是非 Claude 组中由分流转入的部分，不重复相加。`reserved` 仅为待发送预约，单独统计。按账号所在组计数，未托管的旧路径不计入，观察模式通常为空。|
|`active`、`transfers`|前者是 Claude 保护组占用，含待发送预约和旧班仍占用的调用。后者是转入占用，含已经预约的转入请求。两者都不能单独表示全网关在途。|
|`rotation`|本班可用人数及名额、短峰、压力和下次交接缺口。`covered` 表示已验证的当班容量和后续接替能满足计划。按具体服务和型号再用 `model-map test` 核对。|
|`rotation.occupancy_mean_ms`、`rotation.occupancy_p95_ms`|Claude 保护组从发送到释放名额的平均时长和 P95，按已结束的实际调用统计，包含失败和取消。尚未结束的长请求暂未计入。窗口 `occupancy_window_seconds` 默认 300 秒，本进程保留最近至多 32,768 条，实际条数见 `occupancy_samples`。`occupancy_truncated` 为真时，较早的样本已被丢弃，不能代表完整窗口。|
|`failover.scopes`|服务、Key ID、源型号及目标的缺口、转入数量、目录证明、权限和未转入原因。用 `proof_status`、`confirmed`、`scope_size` 判断是否核实缺失，`approval` 表示当前授权与健康状态，`reason` 是上次具体决定。首次真实生成成功后记录 `first_success_ms`。|
|`failover.targets`|实际目标共享的上限、当前占用、令牌、暂停与复核时间。|
|`qps.gateway_5s`、`qps.gateway_60s`|调度开启期间，本进程所有代理服务收到的 HTTP 请求速率。含不同 provider、鉴权失败等，不含管理 IPC。每 100 毫秒聚合，按 5 秒和 60 秒固定窗口折算，启动初期可能偏低。|
|`qps.claude_5s`、`qps.claude_60s`|保护组实际发送的请求速率，按各窗口内的原始请求去重。重试和并行发送的实际次数见 `rotation.attempts_5s` 与 `rotation.attempts_60s`。观察、隔离或 `rotation.traffic_truncated` 时该速率为空。短期速率上升可提前复核替补，每 5 秒最多触发一次，不能单独提高并发或扩池。|
|`queued`|托管的账号和连接等待项，加上旧调度路径的账号等待项。两条路径各自限制队列容量，合计可以超过 `claude.queue.capacity`。托管等待项到期后就让出位置，随后调大 `wait_ms` 也不会恢复。|
|`oldest_wait_ms`|此刻托管账号和连接队列中最长的连续等待时长。无人等待时为空，不包含已完成的等待、原生 GPT 的独立连接等待和上游生成耗时。|
|`metrics.overall`、`metrics.by_route`|托管请求的首次申请数与实际发送次数分列。按匿名服务标识、实际或待申请的模型、组、类型和流式模式拆分。高基数超出上限的部分归入 `metrics.overflow`。|
|`metrics.timeline`|按秒统计的最差 1 秒和 10 秒窗口，以及最近 8 次交接前后各 120 秒的汇总。|

计数从进程启动开始。时延分位数使用最近 60 秒保留的样本，`truncated` 表示样本被截断。每个时延指标总计最多保留 8,192 个样本，单个分组最多 512 个。某一分组每秒产生 100 个样本时，其分位数可能只覆盖最近约 5 秒。`occupancy.p95` 按名额占用时长加权，结合 `coverage_ms`、`complete` 判断是否覆盖完整窗口。`admission_wait` 含首次申请时未等待、被拒和取消的结果，`queued_wait` 仅含等待时长大于零的首次申请，`pre_send_wait` 含实际发送前累计的本地等待。`ttft` 从实际发送算到首个有效内容，`arrival_to_content` 从请求到达算起。没有样本时分位数为空。

观察模式沿用原请求路径，不能依赖托管路径计数判断总体成功率。上线时同时核对网关端到端日志、本地 503、超时、取消、上游 429、原生 GPT 与严格 Claude 的体验。可先将交互等待 P95 ≤ 200 毫秒、P99 ≤ 1 秒及首个有效内容 P95 相对同类健康基线上升 ≤ 200 毫秒作为验收目标。样本不足、请求拒绝增加或成功率下降时先暂停扩大范围。

运行 `crosslane alert events` 可查看支持的事件。使用飞书机器人时，执行 `crosslane config edit webhook`，在原目标的 `events` 中追加 `"pool-scheduling"` 和 `"account-model-unavailable"`，保留原有订阅。前者用于调度容量、换班、目标暂停等风险，后者用于账号目录缩减或具体模型不可用。备用路由获批、首次成功等阶段通知在同一故障中只发一次。已有真实生成拒绝时，仅更新目录或移除该模型不会触发访问恢复通知。仅 Webhook 的机器人省略 `feishu_sign`，开启加签的机器人另填签名密钥。配置格式见完整示例。注意将实际目标的 `enabled` 设为 `true`。真实地址与签名密钥应仅写入本地受保护的配置。

## 7. 降级、回退与迁移

1. 仅额外转入损害体验时，将对应 `partial.mode` 从 `adaptive` 改为 `overflow`。目标 GPT 故障时关闭指向该目标的所有自动分流规则，例如把各规则 `enabled` 设为 `false`。直接别名独立生效，如需停止客户端直接路由，也要单独处理映射。
2. 自动调整异常时，先核对手动并发上限和当班容量，再切 `hold`。如需完全停止自动改模，同时关闭条件规则。已发送的请求继续收尾。
3. 退出前确认客户端已不依赖组别名，同时禁用关联条件规则和组映射，再切回 `observe`。如显示 `retiring`，继续观察排空与轮休。不再依赖组策略且历史义务结清后，才移除配置或回退旧二进制。直接清除 `target_account_group` 会使映射失去组限制。
4. 使用 `crosslane config path` 定位账号文件，其所在数据目录中还会保存 `pool-rotation.json`、`pool-rotation.wal`、`pool-rotation.seq`，旧模式首次启动持有共享锁。启用策略或已有历史检查点时，通过 `pool-rotation.lock` 独占目录，`pool-rotation.gate` 协调锁升级。锁文件还记录初始化状态，须一同保留。迁移时先停止旧实例并确认无在途请求，整体迁移配置和完整数据目录，保持私有权限。不要删除状态文件来解除轮休，不要并行启动使用同一批身份的新旧实例。
5. 若 `storage_error` 非空或状态显示 `isolated`，检查数据目录权限、空间、实例锁、系统时间和检查点一致性。检查点损坏且无法从有效副本恢复时，未知身份不能通过补标签绕过隔离。重启后先复核目录与剩余义务，确认可用容量和告警恢复。相邻的短请求可复用同一身份已经落盘的发送记录，名额仍会在请求结束时释放。若进程在下一次完整检查点之前异常退出，恢复时会对仍标为在途的成员保守地安排轮休。内存中的队列、连接及本进程统计计数不会跨重启续接。
6. 在 Linux 和 macOS 上，调度时钟使用包含系统休眠时间的单调计时源，平台不支持时回退到标准单调时钟。若复核后发现系统 UTC 与调度时钟的差值超过 30 秒，调度会暂停，报 `wall_clock_changed`，并在数据目录留下 `pool-rotation.clock`。普通重启不会解除这项隔离。停机核实系统时间、时间同步和上一个有效检查点，确认时间正确后单独将该标记改名留档，再启动并检查轮休。保留其余调度文件。启动时若发现系统时间早于最近检查点超过 1 秒，会报 `clock_rollback`，需要校正系统时间并重启。


## 8. 验收与排查

切换前，分别记录正常、高峰、掉号和恢复时的结果。对比同一服务、同一型号、相同请求类型的完成率、排队时长、首个有效内容、取消率与费用。普通响应和流式响应分开看。下列命令只读取当前实例状态，不发起推理。

```sh
# 按账号查看当前占用、已发送、常规上限和高负载标记。按服务筛选时，占用量仍是该身份跨服务的合计。
crosslane --json pool list --group claude --model claude-opus-5 |
  jq -r '.accounts[] | [.account_id, .phase, .active, .sent, .ordinary, .hot] | @tsv'

# 按 Claude 账号当前已发送的并发分组，排空中的旧流也要单列。
crosslane --json pool --provider kiro --model claude-opus-5 | jq '
  [.schedule.accounts[]? | select(.group == "claude" or .phase == "draining")]
  | group_by([.phase, .sent])[]
  | {phase: .[0].phase, sent_per_account: .[0].sent, accounts: length}'

# 区分目标在途满、启动令牌耗尽、慢响应和退避。
crosslane --json pool --provider kiro --model claude-opus-5 | jq '
  .schedule.failover.targets[]? |
  {model, status, inflight, limit, tokens, slow_count, slow_total, retry_at_ms}'
```

- 例如 32 人当班、每人 2 路，16 人失去 Opus 且没有可用替补时，剩余普通容量为 32 路。若有 50 路兼容请求、没有在途旧流和可借额度，则最多需要补 18 路。继续掉号时每次根据当前真实缺口重新计算。
- 如果 GPT 转入请求很快完成，`inflight` 会回落，但已经使用的启动令牌仍要按速率补充。示例中一次用完 50 枚，期间不再消耗且目标健康时约需 10 秒补满。连续多波与每波前补满的结果会不同。请单独检查原生 GPT 与严格 Claude 的成功率。
- 验证跨班长请求时，记录原账号停止接新请求的时间、最后一个旧流结束时间和轮休截止时间。排空期间仍有占用是正常现象。重启后不应缩短原有轮休，也不应一次性放开全部刚恢复的身份。

从源码验证时可在仓库根目录运行以下回归用例。端到端用例使用本地模拟上游和临时账号，覆盖缺失复核、严格原型号、转入和恢复。另有双故障场景验证 Claude 全部消失且 GPT 返回模型级 503 后，后续请求不会重复提交到 GPT。Claude 恢复后能独立接单。

```sh
cargo test --locked -p crosslane-pool --lib
cargo test --locked -p crosslane --test cli_actions scheduling::
cargo test --locked -p crosslaned --test end_to_end kiro_scheduling::
cargo test --locked -p crosslaned --bin crosslaned alerts::scheduling::
```

需要复现 18 秒长请求下的过载保护时，单独运行以下本地测试。测试创建 120 个模拟账号，固定 50 个当班，每号最多 2 路。客户端按每秒 100 次连续发送 2 秒，模拟上游把每次调用保持 18 秒。断言包括实际发往上游的型号和次数、每号占用、有效回复、超额请求的 503 与 `Retry-After`，以及收尾后预约和队列是否归零。这个短时过载用例只验证准入边界，不能代表生产吞吐。

```sh
cargo test --release --locked -p crosslaned --test end_to_end \
  kiro_scheduling::one_hundred_qps_with_eighteen_second_generations -- --ignored --exact
```
