# 共享世界与自主生活节律

一个永远秒回、离线即静止的对话接口无法让人产生“她在过自己的人生”的真实感。`crates/world` 通过**人格中性的共享世界地图**、**闭式双过程生理作息**、**有限注意力与打断代价**以及**克制多源主动引擎**，让 Silian 在无人聊天时依然持续推进自己的生活，并把真实的时间、精力与在场代价反馈到互动体验中。

---

## 1. 共享世界地图包（`WorldMapPack`）

核心引擎严禁硬编码任何真实城市、地点或角色专属设定；所有空间拓扑由外部世界包（如内置中性示例 `worlds/example/world_map.toml` — “示例日常街区”）驱动，多个人格实例可挂载到同一 `world_id` 共享空间与外部现实锚点：

- **地点节点（`LocationNode`）**：包含稳定 `id`（如 `home:study`、`street:cafe`、`park:riverside`）、区域分组 `zone`、室内外属性 `indoor`、开放时段 `open_hour..close_hour`（支持跨午夜）、可执行活动标签 `affordances`、氛围标签 `ambient_tags` 与回复摩擦度 `ReplyFriction`（`Low` / `Medium` / `High`）。
- **通行边与最短路（`LocationEdge`）**：记录通行方式（`walk` / `metro` 等）、耗时 `travel_ms` 与途中摩擦度；通过纯函数 Dijkstra 算法 `shortest_path` 计算真实移动耗时，移动过程（`Moving`）本身占据时间与注意力。
- **外部现实锚定**：支持通过地理坐标对接实时天气与日出日落，并在无外网或离线测试时通过 `deterministic_fallback_weather` 确定性生成一致天气；结合 `classify_calendar_day` 区分工作日、周末与节假日。

---

## 2. 自主日常节律与双过程睡眠模型

个体作息与活动偏好定义在实例数据文件 `life_profile.toml`（`LifeProfile`）中，由纯函数 `step_world_life` 按显式业务时间闭式推进（零 `SystemTime`、零非确定性随机）：

### 2.1 双过程睡眠状态机（`SleepPhase`）

```mermaid
stateDiagram-v2
  [*] --> Awake
  Awake --> Drowsy : 睡眠压力高 & 接近理想入睡点
  Drowsy --> StayingUp : 上头活动 / 热聊 / 熬夜倾向
  Drowsy --> TryingToSleep : 准备入睡
  StayingUp --> TryingToSleep : 精力耗尽 / 活动结束
  TryingToSleep --> Insomnia : 睡前高刺激 / 高压力
  TryingToSleep --> Sleeping : 入睡潜伏期结束
  Insomnia --> Sleeping : 失眠窗口结束
  Sleeping --> MidnightWake : 偶发半夜短醒
  MidnightWake --> Sleeping : 重新入睡
  Sleeping --> WakingUp : 达到计划醒来时刻
  WakingUp --> Awake : 醒来缓冲期结束
  Awake --> Nap : 高睡眠债午后小憩
  Nap --> Awake : 小憩结束
```

状态持续跟踪睡眠压力 `sleep_pressure_bp`、累积睡眠债 `sleep_debt_ms`、近期神经刺激度 `recent_stimulation_bp`、精力 `energy_bp`、社交电量 `social_battery_bp` 与压力 `stress_bp`（全部使用 `0..=10000` 整数基点），并产出客观的次日睡眠摘要供 L4 动态情境自然提及。

### 2.2 日常生活闭环：活动、饮食、意图与日记

- **活动块调度（`ActiveLifeBlock`）**：综合当前时段、地点开放状态、天气（雨天降权户外活动）、精力、社交电量、近期去重记录（防止重复同一模板或连续高强沉浸）与活动结束后的自然留白（`idle_until_ms`），自主选择下一个活动块并在不同地点间真实移动。
- **生理饥饿与独立预算两段式饮食规划**：纯函数 `compute_hunger_bp` 随距上一餐时长推进饥饿感并提高饮食活动权重；开饭时采用独立每日 LLM 预算分两步规划“当下胃口 → 具体菜品”（强制去重近期菜名，预算耗尽或无模型时无缝回落确定性菜池）。
- **每日松散意图与昨日账本日记**：每日清晨生成 3–5 条不带僵硬钟点刻度的松散生活意图（`life_intentions`），次日基于实际发生的活动、饮食与未完成意图生成昨日简短日记与高光（`life_diaries`），与意图共享独立小额生活预算，自然滋养长期连续性。

---

## 3. 有限时间、在场代价与打断裁决

每项活动模板声明可打断级别 `Interruptibility`：

| 级别 | 典型场景 | 收到消息时的默认行为 |
| --- | --- | --- |
| `Free` | 居家留白、刚结束活动、热聊粘性窗口内 | `Immediate` — 正常即时响应（走聊天合批） |
| `SoftBusy` | 散步、吃饭、看书、整理笔记 | `DeferUntil` — 短延迟至自然抬头间隙 |
| `HardBusy` | 深度专注、沉浸游玩、洗澡、拥挤通勤 | `DeferUntil` — 真实挂起至中场 `checkpoint_ms` 或活动结束 |
| `Asleep` | 深/浅睡眠与醒来缓冲期 | `DeferUntil` — 挂起至醒来缓冲结束后统一查看并回应 |

- **有限例外打断（`InterruptNow`）**：仅当 Owner 显式管理命令、亲近联系人紧急急事或失眠期间偶发看手机等受控条件触发时才立即打断，并向 L4 注入客观短注（如刚被打断），同时记录真实的精力或睡眠债代价。
- **自然对话粘性与礼貌收尾**：私聊活跃互动会短暂维持“手机在手”的 `chat_engaged_until_ms` 粘性窗避免聊到一半突然失踪；命中 `is_natural_closing_message`（如“晚安”“先去忙吧”）时立即优雅释放粘性窗，回归自主日程。
- **外部活动锁（`ExternalLock`）**：当插件（如 Minecraft 联机游玩）开启长时外部任务时，可通过 `PluginHost` 申请外部活动锁，与生活状态机统一协调在场状态与聊天气氛。

---

## 4. 克制多源主动陪伴引擎

主动消息遵循“**有缘由、看时机、受预算、可观测、绝不刷屏**”原则，由纯函数 `evaluate_proactive_companion` 与独立状态表驱动：

### 4.1 四类主动动机源

1. **`FollowUp`（对话记挂）**：确定性识别对方在聊天中提到的后续事项（如次日面试、考试、体检、感冒不适等），在合理时间点生成温和跟进候选。
2. **`LifeSpillover`（生活外溢）**：完成一件有趣的自主活动、去过新地点或遇到值得分享的生活瞬间时产生分享缘由。
3. **`CommitmentReminder`（承诺提醒）**：来自前瞻记忆或已确认约定的临期提醒，具备最高时机优先级。
4. **`IdleCheckin`（低频破冰）**：白名单联系人长期无互动（默认超过 36 小时）时低频产生轻量问候候选。

### 4.2 多重防打扰门控与 Shadow 观测模式

- **三态运行模式**：`off`（关闭）、`shadow`（只演练拟稿与审计，不实际外发，用于上线前调优）与 `send`（正式外发）。默认 fail-closed 且 `allowed_private_peers` 为空。
- **十重顺序裁决**：白名单校验 → 授权与证据仍有效校验 → 过期检查 → **并发入站抑制**（对方刚发消息立即让路）→ 刚聊完冷却 → **生活作息在场门控**（睡眠/移动/沉浸忙碌自动延后）→ 安静时段（默认 23:00–07:00）→ **连续未回复指数退避**（连续未回达阈值后暂停，防止骚扰）→ 单日每联系人预算上限。
- **表达自否决权（`[SKIP]`）与强制审查**：真正落笔前调用 `Express` + `Review`；若表达模型判断当前素材平淡或并无分享欲，可返回 `[SKIP]` 主动放弃本次发送（不消耗当日预算、不递增未回复计数），通过后仍须经 `OutputLeakGuard` 与 `Review` 双审方可入队外发。
