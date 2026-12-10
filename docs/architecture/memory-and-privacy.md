# 记忆系统与隐私隔离

Silian 的核心主张之一是“**全局唯一生命史，多视角严格隔离**”：无论来自 WebChat、OneBot 私聊还是不同群聊，背后都是同一个个体与同一条事件流，但“世界发生了什么”“她何时知道”“她如何判断”与“此刻可以对谁说”在存储、检索与输出三层均被严格解耦。

---

## 1. 单写者事件溯源与持久化底座

持久化由 `crates/store-sqlite` 承载，采用 SQLite 单写者架构（强制 `WAL`、`foreign_keys=ON`、`synchronous=NORMAL`、`busy_timeout=5000`）：

- **单写者任期与版本 CAS**：个体头记录维护单调递增的写入任期（`term`）与状态版本号。模型推理与网络 I/O 全部在数据库事务与锁之外执行；返回后在单一原子事务内复检任期、版本、权限与受众，一次提交领域事件、输入完成标记与待发动作。
- **纯增量 Schema 演化（`v1..=v24`）**：所有历史版本均通过纯增量新增表/索引演进，**绝不对既有权威表执行破坏性 `ALTER TABLE` / `DROP TABLE`**，保证历史 journal 与快照跨版本无损重放。
- **权威表与派生索引分离**：
  - 权威记录（事件流、记忆来源、修订、墓碑、社交状态、待发动作等）进入 `history.rs` 哈希链、封存尾段与 WAL 热备份（`silian backup snapshot` / `silian backup verify`）。
  - FTS5 倒排表、二进制向量、图谱 FTS 与人物卡缓存均属于可重建派生视图，恢复或切换嵌入模型后可确定性重建（`silian memory reindex`）。

---

## 2. 一条生命史，多重视角建模

每条记忆来源以运行域 + `(instance, kind, id)` 构成稳定来源键（`SourceKey`），并按修订号 `rev` 演化：

1. **客观发生 vs. 获知时刻**：区分 `occurred_at`（事件发生时间）与 `known_at`（个体首次打开并感知到的时间）及事实有效期 `[valid_from, valid_until)`。未呈现、已略过或晚于当前认知时刻的消息绝不进入推理。
2. **主体、陈述者与归属类型（`Attribution`）**：明确区分 `SelfReport`（自述）、`Observation`（直接观察）、`Hearsay`（他人转述）与 `Inference`（个体推测）。例如甲在私聊中评价乙与丙的关系，落库保留“陈述者=甲、类型=转述”，既不自动变成客观事实，也不授予乙或丙读取甲私聊的权限。
3. **可追溯更正与遗忘**：支持用户本人在原私聊通过 `/记忆 更正 <id>` 修正旧说法（保留原认知轨迹，生成新修订使旧关系边退出当前投影）与 `/记忆 忘记 <id>` 彻底撤销来源及所有依赖派生条目，支持单调递增的删除水位防旧快照回魂。

---

## 3. 滑动窗口、结构化工作记忆与长期记忆生命周期

Silian 将短期会话、结构化工作记忆与长期记忆分层衔接：

- **近期对话窗口 + 滚动摘要**：优先为当前相邻话轮与硬性承诺预留上下文预算；超出窗口或空闲超过阈值（及跨本地日界）时，由 `Role::Summarize` 压缩连续已提交区间，保留覆盖的 `seq` 区间与可核来源引用。若摘要混入跨权限域内容或源事件被撤权，调用模型前自动失效并从获准原文重建。
- **原子化长期记忆（`memory_meta`）**：每条记忆原子标注 `AtomType`（`episodic`、`factual`、`relational`、`preference`、`planned`、`summary`），使用整数基点 `0..=10000`（消除浮点序列化抖动）记录 `importance_bp` 与 `confidence_bp`。
- **类型化 TTL 与衰减模型**：
  - 按类型采用 `Exponential`、`Linear` 或 `Step` 衰减曲线计算生命周期（如日常片段 7 天、临时计划 2 天、偏好 60 天、长期事实 180 天）；
  - `pinned = true` 或高重要度（`>= protect_importance_bp`）豁免衰减；多次召回触发强化（`reinforcement_count`）；
  - 低重要度且超龄条目自动转入 `archived`（可经 Admin WebUI 恢复），后台可对同域低权重碎片执行余弦相似度聚类整合（`consolidation`）。
- **规范化社交知识图谱**：通过 `memory_graph_nodes` 与 `memory_relation_meta` 将别名、群名片、昵称与可信 `person:` ID 归一化，且节点仅通过授权活跃边可访问——当某私密来源被遗忘导致节点活跃边归零时，写事务同步清理孤立节点，避免侧信道残留。

---

## 4. 混合检索引擎（FTS5 + 二进制向量 + 图谱 + Agentic Recall）

```mermaid
flowchart TB
  Q["当前查询 + 近 N 轮同域扩展"] --> GATE["1. 前置权限裁剪 (silian-policy)<br/>Scope / MembershipProof / known_at / Active"]
  GATE --> FTS["文档路: 纯 Rust FTS5<br/>ASCII + CJK 二元组"]
  GATE --> VEC["向量路: SQLite f32 LE BLOB<br/>余弦相似度"]
  GATE --> GRP["图谱路: memory_graph_fts<br/>授权活跃关系边"]
  FTS --> FUSE["2. QueryIntent 意图动态调权融合<br/>仅在授权候选集内计算 DF"]
  VEC --> FUSE
  GRP --> FUSE
  FUSE --> DECAY["3. 重要度 + 类型化衰减 + 近期保底槽位"]
  DECAY --> MMR["4. MMR 多样性重排 (+ 可选 Reranker)"]
  MMR --> AGENT["5. Deliberate 按需只读深挖<br/>memory_search / memory_read_source / memory_graph_neighbors"]
```

- **权限前置（Fail-Closed）**：检索与词项统计（DF）**严格限定在当前 `Reader` 获准的候选子集内**，被拒域的文本不会影响排序分数、图邻居计数或推荐结果。
- **纯 Rust 分词与紧凑向量**：`silian-memory` 零外部 NLP 依赖，使用 ASCII 词元 + CJK 二元组驱动 SQLite FTS5，向量以小端序 `f32` BLOB 紧密存储。
- **可选 Reranker 出网隔离**：外置重排端点显式受 `allow_private_data` 约束；当该值为 `false` 时，任何私聊或包含私域候选的查询绝不向远端发送文本，静默回退本地双路融合结果。
- **回合内受控主动深挖**：`Deliberate` 可按需调用 3 个零副作用只读记忆工具（`memory_search`、`memory_read_source`、`memory_graph_neighbors`），全部复用同一权限域与 `e#` 证据引用体系。

---

## 5. 严格隐私边界与分级跨聊连贯

跨聊连贯性是“同一个活人”体验的关键，但必须在零越权泄密前提下实现：

### 5.1 作用域与成员证明（`silian-policy`）

- **`Scope`**：`Private(person_id)`、`Group(conversation_id)`、`OriginalPrivate(person_id, conversation_id)`（历史迁移私密记录锁定原会话）。
- **`MembershipProof`**：群来源在私聊中跨群召回时必须持有有效成员证明；成员退群立即在本地事务截断成员有效期，重入群成员仍无法读取缺席期间历史消息；解除跨渠道绑定后旧账号立即失去经该 `person_id` 取得的私域访问权。

### 5.2 三级披露分类（`DisclosureLevel`）

| 级别 | 语义 | 群聊可用性 |
| --- | --- | --- |
| `PrivateStrict`（默认） | 严格私域记忆 | **永不进入 `Express`**；仅在配置开启且 `Deliberate` 与 `Review` 双端均具备 `allow_private_data` 时，作为不可披露的内部参考影响决策取舍，并受 `Review` + `check_group_private_leak` 双重拦截 |
| `ShareableProfile` | 非私密公开称呼、爱好与偏好 | 必须由原子记忆显式分类且通过确定性 PII/敏感过滤器 `is_sensitive_for_group_share`；**仅当该 `person_id` 本人在群内发言时**作为公开画像自然参考 |
| `PublicRoom` | 群内原生公开记录 | 严格限定于原群 `Group(g)` 有效成员可见，绝不跨群泄露至另一群 `Group(h)` |

### 5.3 群 → 私聊被动背景连贯

在配置开启 `group_to_private_enabled` 时，私聊回合可按时间窗注入该用户近期在同一已授权群中实际互动过的少量片段（`CrossChatSnippet`），并明确标注为**被动背景**：仅当对方在私聊中主动指代或延续该群话题时才自然承接，不在用户未提及时突兀把群话题带到私聊追问。
