# 渠道抽象与桥接框架

Silian 通过统一的渠道抽象层将“多端接入协议”与“单一个体生命史”彻底解耦：任何渠道适配器都只负责协议编解码、鉴权握手、动作投递与回执上报，所有会话去重、身份绑定、权限边界、记忆检索与认知决策全部收敛至同一条 `silian-runtime` 路径。

---

## 1. 渠道抽象层（`crates/channel-api` / `silian-channel-api`）

`silian-channel-api` 定义了核心内核与所有外部通信渠道之间的最小正交 Trait 边界：

| 抽象 Trait | 职责边界 | 典型实现 |
| --- | --- | --- |
| `ChannelAdapter` | 渠道生命周期启动/优雅停机、入站事件标准化为 `PlatformMessage` / `PlatformNotice` 并递交运行时、领取已提交待发动作并回写送达结果 | `silian-channel-webchat`、`silian-channel-onebot` |
| `ChannelControl` | 按需主动控制面能力：查询连接健康快照、触发单次群成员列表同步、按 `media_ref` 拉取入站图片字节及渠道级群管理动作 | OneBot v11 连接控制句柄、WebChat 本地桩 |
| `SocialFeed` | 可选的渠道社交动态抽象（如空间/动态拉取、草稿发布、Dry-Run 预演与审计边界），独立于即时聊天主干 | 支持动态流的渠道适配器（默认可选关闭） |

### 1.1 规范化领域对象

- **路由与来源（`Route` / `Origin` / `Peer`）**：每个外部渠道账号以 `(instance, self_id)` 唯一标识，配合单调递增的连接代次 `generation` 防旧连接脏写；会话以 `Peer::Private(user_id)` / `Peer::Group(group_id)` 区分。
- **结构化消息段（`Segment`）**：将原始协议帧解析为强类型段（`Text`、`At`、`Reply`、`Image(ImageRefData)`、`Unsupported`），原始 JSON 严禁穿透适配器边界进入领域层。
- **稳定入站幂等键**：由 `(channel_kind, instance, self_id, peer_kind, peer_id, message_id)` 与内容摘要共同保证“同键同载荷幂等返回原 `input_id`，同键异载荷报 `Conflict`”。

---

## 2. 内置浏览器 WebChat（`crates/channels/webchat`）

执行 `cargo run -- chat`（或 `silian chat`）即可在本地回环地址启动内置多用户/多群组浏览器聊天渠道（默认 `127.0.0.1:8173`），实现零外部 IM 依赖的开箱体验与端到端回归测试：

- **完整等价路径**：支持多测试角色凭据签发（`POST /api/dev/sessions`）、私聊与群聊会话、结构化 `reply_to` 与 `mention_self`、按事件游标增量拉取（`GET /api/conversations/{id}/events?after=N`）。
- **语义对齐**：与 OneBot v11 共享完全一致的收件去重（`202` / `409`）、权限检查、隐私隔离、5 角色认知与交付状态机，也是离线自动化 E2E 测试套件（`tests/`）的首选本地入口。

---

## 3. 标准 OneBot v11 适配器（`crates/channels/onebot`）

执行 `silian serve` 启动生产服务时，可按需启用内置标准 OneBot v11 反向 WebSocket / HTTP 适配器（默认监听 `6199/ws`），严格遵循开源 OneBot v11 协议边界：

### 3.1 握手鉴权与连接代次

- HTTP Upgrade 严格校验路径、`Authorization: Bearer`（常量时间比较 `constant_time_eq`）、`X-Self-ID` 与 `X-Client-Role: Universal`；错路径返回 `404`、错凭据返回 `401`、账号不符返回 `403`。
- 握手成功后发起只读 `get_login_info` 复核身份一致后才开放业务入站；每个新连接推进 `generation`，连接断开时优雅记录 `connection_gaps`。

### 3.2 增量成员追踪与零轮询风控

- 每个连接代次就绪后，仅对已启用对话或群管理的群执行**单次**初始 `get_group_member_list` 同步，彻底避免高频周期轮询。
- 运行期间通过 `group_increase` / `group_decrease` 通知在纯本地 SQLite 事务内增量维护成员有效期与群角色表，0 额外 RPC；退群立即截断成员权限，重入群不泄露缺席期间历史。

### 3.3 出站交付与 `echo` 精确对账

```mermaid
stateDiagram-v2
  [*] --> Pending : 内核随决策原子提交动作
  Pending --> Sending : 分配唯一 echo + generation 登记尝试
  Sending --> Confirmed : 收到 ok & retcode=0 & platform_msg_id
  Sending --> Pending : 可证明未送出 (预发送拒绝/未写 socket, <=3 次)
  Sending --> Failed : 不可重试失败或耗尽重试
  Sending --> Unknown : 写出后断线 / 超时 / 响应模糊
  Unknown --> Confirmed : 仅同路由匹配原 echo 有效回执对账
```

- **绝不盲目重发 `Unknown`**：默认 `reliable_idempotency = false`，在写出后断线或超时且无法确认是否已达对端时保持 `Unknown`，防止网络抖动导致重复刷屏；已确认的 `platform_msg_id` 写入 `platform_receipts`，用于后续准确识别 `ReplyToSelf` 与展开引用上下文。
- **跨容器零共享盘富媒体**：入站支持标准 `image` 与 `json` 卡片段；出站图片经白名单/大小/魔数校验后以标准 `base64://` 段发送，支持 `silian` 与 OneBot 对端跨容器纯私网通信。

---

## 4. 社交动态与渠道管理（`SocialFeed` & `ChannelControl`）

- 渠道管理动作（群禁言、撤回、群名片等）与社交动态发布均被收敛在独立的权限与审计子系统中，默认关闭且严格受 `owner` / 白名单与策略门控约束。
- 社交动态（`SocialFeed`）支持独立的草稿生成、审查与 **Dry-Run 预演模式**，所有外发与审核结果写入独立审计表，零明文密钥落盘。

---

## 5. 可插拔 IM 桥接框架（`bridges/im-bridge` / `@silian/im-bridge`）

仓库在 `bridges/im-bridge/` 提供了一套纯 TypeScript 编写的、开源合规的可插拔桥接参考框架（`strict: true`、`noUncheckedIndexedAccess: true`、生产源码零 `!` 非空断言）：

```mermaid
flowchart LR
  DRV["Pluggable Driver<br/>(Mock Driver / 自定义合规 SDK 驱动)"] <-->|UDS NDJSON IPC| ADP["@silian/im-bridge Adapter<br/>短 ID 映射 / 媒体暂存 / 协议编解码"]
  ADP <-->|标准 OneBot v11 Reverse WS| CORE["Silian Core<br/>crates/channels/onebot"]
```

- **两段式解耦架构**：
  1. **Driver 侧**：通过本地 Unix Domain Socket（行分隔 NDJSON IPC）上报事件与响应指令；主仓自带完整的 **Mock Driver**，可用于零外部账号的完整离线 E2E 联调与回归测试。
  2. **Adapter 侧**：负责短 ID 映射、规范化消息段转换、受边界约束的临时媒体暂存（严格目录权限与 LRU/TTL 垃圾回收）以及面向 `silian serve` 的标准 OneBot v11 反向 WebSocket 客户端（含自动重连与心跳）。
- **合规边界声明（Protocol-Only）**：Silian 主仓、Docker 编排模板及 `@silian/im-bridge` **仅实现开放标准协议（WebChat、标准 OneBot v11 反向 WebSocket `ws://<host>:6199/ws`、通用 UDS IPC 抽象与 Mock Driver）**，不包含也不捆绑任何针对私有 IM 客户端的非官方逆向挂钩、二进制注入、票据提取或第三方客户端容器。生产部署建议优先使用内置 WebChat 或各平台官方合规协议；任何外部 OneBot v11 实现均由第三方社区独立维护，接入风险与平台条款合规由运维方自行承担。
