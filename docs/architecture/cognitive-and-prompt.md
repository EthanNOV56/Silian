# 认知管线与提示词分层

Silian 将 LLM 严格定位为“可替换的认知器官”，而非人格与状态的所有者。所有状态裁决、权限校验、记忆落库与消息投递均由确定性 Rust 内核控制；所有模型 I/O 统一穿过 `silian-model` 的受控网关边界（设计文档中的 `unsafe_llm` 信任边界），输出只作为**不可信提案（Proposal）**进入校验与原子提交。

---

## 1. 五角色正交认知管线

Silian 认知层由 5 个职责正交的逻辑角色组成，可在 `ProviderHub` 中独立绑定不同模型与采样参数：

| 角色 | 职责定位 | 输入范围 | 产出与写权限 |
| --- | --- | --- | --- |
| `Deliberate` | 意图裁决、事实选用与受控工具调用 | 获准上下文、候选事实 `e#`、工具声明、私聊参考（仅双联锁通过时） | 闭合决策提案（回复 / 沉默 / 延后 / 工具调用）、目标说话人与 `StanceHint`；**不生成最终措辞** |
| `Express` | 面向特定听众组织第一人称自然表达 | 审定后的意图、可披露事实子集、人格与当前情境、`StanceHint` | 单轮候选用语；**结构层面永不接收 `private_context`** |
| `Review` | 面向当前受众的硬边界二值审查 | 草稿、本轮不可信输入 `presented`、允许声称集与受保护私密清单 | `allow: bool` 与离散 `ReviewRejectCode`；只否决不改写 |
| `Reflect` | 回合后单写者顺序反思与社交演化 | 本轮叶消息、助手回复、在场候选人物与当前关系摘要 | 关系三元组、受归属 `memorize` 原子、离散 6 档 `SocialGrade` |
| `Summarize` | 长对话窗口滚动压缩与经验沉淀 | 超出滑动窗口的连续已提交消息区间 | 溯源摘要 + 结构化 `ExtractedAtom`（带类型、重要度与披露建议） |

```mermaid
flowchart LR
  IN["已获准呈现批次<br/>PresentedMessage[]"] --> DL["1. Deliberate<br/>闭合意图 + 受控工具环"]
  DL -->|Reply 意图 + 公开事实子集| EX["2. Express<br/>第一人称自然表达"]
  DL -->|Silent / Defer| CM["内核原子提交"]
  EX --> GD["确定性代码守卫<br/>泄漏/伪造/标签检查"]
  GD --> RV["3. Review<br/>受众边界与事实复核"]
  RV -->|Pass| CM
  RV -->|可修复拒绝码<br/>至多 1 次静态纠偏| EX
  RV -->|PrivateLeak / AdversarialUnsafe| SL["硬静默退化"]
  CM --> RF["4. Reflect (同单写者顺序)<br/>叶来源修订栅栏 -> 关系/记忆/社交落库"]
```

### 1.1 有限闭合空间与分级自愈重试

- **闭合态度枚举 `StanceHint`**：`Normal`、`GentleCare`、`BriefCautious`、`Playful`、`FirmBoundary`，防止自由文本指令漂移。
- **分级审查码 `ReviewRejectCode`**：
  - `PrivateLeak` / `AdversarialUnsafe`：触发**硬静默**，0 次重试，直接保护边界。
  - `AttributionMixup` / `UnverifiedClaim` / `InternalTagLeak`：允许**至多 1 次**自愈重试；向 `Express` 仅传入类型级锁死的静态纠偏常量字符串（`&'static str`），**绝不把模型自由文本或 `protected_context` 回灌到表达模型**。
- **回合后单写者 `Reflect` 与叶来源栅栏**：回合提交完成后，在同一单写者线程顺序执行 `Reflect`。落库前强校验本轮全部叶消息仍为 `state = 'active'` 且未被撤回；一旦任一叶消息已撤回或遗忘，整事务 0 写入安全放弃。
- **离散 6 档社交演化 `SocialGrade`**：`WarmPositive`、`NormalPositive`、`TrivialNeutral`、`MildFriction`、`SeriousConflict`、`SincereRepair`，杜绝任意浮点打分抖动；且若某发言人触发语境化对抗标记，代码硬拦截一切正向或修复提案。

---

## 2. L1–L6 提示词分层与 KV-Cache 稳定性

为兼顾人格一致性、数据/指令隔离与推理成本（Prefix KV-Cache 命中），提示词严格按变化频率分为 6 层（系统提示词 L1–L5 + Wire 用户载荷 L6）：

| 层级 | 位置 | 变化频率 | 内容与核心约束 |
| --- | --- | --- | --- |
| **L1 角色头与核心契约** | System | 静态 | 角色职责边界、数据与指令严格隔离声明、单 JSON 对象输出协议；`Express` 采用对等个体表达框架，剔除客服腔模板词 |
| **L2 静态人格基底** | System | 按人格静态 | 身份定位、日常纹理（`daily_texture`）、原生记忆、负面正典（`negative_canon`）、表达习惯/语感提示（`voice_cues`，仅 `Express`）与世界书；空字段整节省略（“缺席即真的缺席”） |
| **L3 稳定策略与安全规则** | System | 低频静态 | 搜索策略、反提示词提取、群聊多主体归属纪律与安全红线 |
| **L4 动态回合情境** | System | 每回合变化 | 本地时段、在场态（`Presence`）、当前/刚结束活动、饥饿与日常节律摘要、当前心情与关系档位分寸、`natural_join` 群聊接话约束、插件只读上下文钩子与知识库规则/笔记轻召回 |
| **L5 尾部格式锚点** | System | 条件静态 | 位于安全规则之后，锚定单 JSON 输出格式与中性占位符，防止长上下文稀释输出契约 |
| **L6 接地用户载荷** | User Wire | 每回合变化 | 仅传递结构化任务数据（去重剥离已在 L2 渲染的人格块）：`PresentedMessage[]`（说话人展示名、`@` 目标、引用上下文、正文）、近 10 条 `group_thread_context`、带编号的获准事实 `facts` 与被动背景 `cross_chat_context` |

**KV-Cache 不变量**：同一人格在同配置下跨回合切换心情、时段、在场状态、关系档位、插件钩子或知识库召回时，**L1–L3 静态前缀保持逐字节完全一致**，最大化上游推理引擎前缀缓存命中率。

---

## 3. 接地规则与确定性后置守卫

模型输出不能仅凭提示词约束信任，内核在 `Express` 之后强制运行多层确定性代码守卫：

1. **内部指纹与凭据防漏（`OutputLeakGuard`）**：拦截内部字段名、提示词片段（含 18 字滑窗与 Base64 编码重叠检测）、环境变量名与私钥模式。
2. **内部身份标签防漏**：群聊上下文使用统一展示名 `展示名(u:<短ID>)` 以防止同昵称混淆，后置守卫强力拦截任何对外文本中残留的 `(u:<digits>)` 标签。
3. **群聊私域防泄密闸门（`check_group_private_leak`）**：当群聊 `Deliberate` 曾参考说话人受控 `private_context` 时，在 `Review` 通过后仍强制对最终草稿执行 10 字符滑窗与显著标识比对，命中即阻断外发并落审计与异常记录。
4. **未证实声称与语境对抗识别**：`ReviewInput` 透传本轮不可信 `presented`，允许自然接梗或确认对方刚说出的名字，同时拦截凭空捏造的承诺或已完成声明；对抗检测引入 `AdversarialContext`，对群内未指向自己的消息不误伤群友社交状态。

---

## 4. 聊天合批、群聊自然接话与自动分段回复

### 4.1 私聊输入中防抖合批

- 针对已授权私聊开启 `private_debounce_ms` 后，普通连续消息按尾窗自动合并进同一未呈现批次，仅触发一次 5 角色认知链路。
- 支持渠道 `InputStatus`（输入中）动态顺延 `wake_at`，并在收到 `typing = false` 后收敛加速；任何情况下总等待时间受 `private_max_wait_ms` 硬上限封顶。
- 显式 `/` 命令豁免等待立即执行；若某条消息在尚未呈现前被撤回（`MessageRecalled`），直接标记抑制且跳过模型调用，零冗余开销。

### 4.2 群聊三层门控与微窗口合批

1. **纯代码结构化定向分类（`GroupAddressing`）**：入站即判定为 `DirectMentionSelf`、`ReplyToSelf`、`DirectToOther` 或 `OpenFloor`。**`DirectToOther` 一票静默**，杜绝抢答群内双人对话。
2. **微窗口合批与中途转向撤销**：命中的群消息可在 `group_batch_window_ms` 内聚合连发补充；若 `OpenFloor` 候选在窗口期内发现同发言人紧接着 `@他人`，自动撤销唤醒资格。
3. **无随机克制接话与群轻门控**：基于持久化 `GroupConversationHeat`（接续对话窗、5 分钟回复密度硬上限、指数衰减疲劳分、近期双人互指探测、退让词识别），叠加可按群覆盖的关键词直通与确定性哈希轻门控（以 `input_id` 作种子，确保入站与开回合判定严格一致）。

### 4.3 确定性自动分段回复

- `plan_segmented_reply` 为 100% 确定性纯函数（以 `action_id` 作种子）：按标点或自定义分隔词切分气泡，自动保护 URL、小数与引号，长文超 `words_count_threshold` 整条发送，命令与系统提示永不分段。
- 支持 `Log`（按字数对数曲线估算拟人打字延迟 + 确定性抖动）与 `Random` 两种间隔策略。
- 持久化分片状态机（`delivery_parts` / `delivery_part_attempts`）：每片独立追踪 `pending -> claimed -> sending -> confirmed / failed / unknown / suppressed`，断线或撤权绝不重发已确认前序气泡；每片确认后的平台 `message_id` 均登记回执，确保用户引用连发气泡中的任意一条都能准确还原上下文。
