# test · 覆盖与验证证据

test 根据 plan 的验收条件设计断言，可在 coding 完成前复现缺陷或准备样例。收到实现后，从受影响的入口复验。test 负责测试代码、合成 fixture 和证据记录。生产聊天正文、登录态、凭证和数据库不得进入源码、fixture 或测试输出。

## 选择测试与断言

逐项把验收条件对应到“入口、输入或故障时点、返回值、持久状态或外部动作、覆盖它的用例”。在能观察到该结果的层级验证：领域规则用固定时间和输入，数据库事务用临时 SQLite，协议映射走实际适配器入口，跨层行为沿正常调用链。优先复用能捕获回归的用例，缺少断言再补。修复缺陷时先观察旧行为触发失败，修复后用相同输入复跑。

| 涉及行为 | 必查场景与断言 |
| --- | --- |
| 协议或身份 | 相同合成私聊、群聊样例经两个渠道入口，比较身份、受众、动作与错误映射。若某适配器尚待实现，保留对应验收样例并标为待验。 |
| 入站去重 | 同键同载荷返回原结果，同键异载荷按契约冲突。核对并发重投、重开后的输入数和事件数。 |
| 记忆、授权或模型调用 | 在合成私聊中植入可识别标记。检查召回集、回放 provider 收到的实参和最终输出，在离群、解绑或受众改变后再次读取与交付。 |
| 事务或交付 | 在竞争提交、提交后重启、发送后缺回执三个时点注入故障。核对事件、待发记录、实际发送次数及未知状态，检查恢复时是否按渠道能力对账。 |
| 持久格式迁移 | 从已发布旧格式的合成样例升级、重开并再次迁移。比对有效记录、删除记录、可见范围及待发动作。 |

**入站去重示例。** 本地入口 `POST /api/conversations/dm-a/messages` 在成功收件后返回 202 和 `input_id`。验收时让有权访问的甲用同一客户端消息键并发提交相同文本，两次应取得同一个 ID。只改文本再投，应得到 409。重开后重投原消息，仍应取回原 ID。存储层已有 `durable_authorized_receipt`，覆盖上述 ID、冲突和重开语义，并断言 inbox、events、event_readers 各一条。若改动的是 HTTP 映射，还要从路由断言状态码和响应体。对应实现见[WebChat 渠道路由](../../crates/channels/webchat/src/lib.rs)和[存储用例](../../crates/store-sqlite/src/lib.rs)。

在仓根迭代时可以定向复跑，例如：

```bash
cargo test -p silian-store-sqlite --locked durable_authorized_receipt
```

确认过滤命令实际选中了目标用例。代码改动交付前执行[生产就绪与依赖治理红线](production-readiness.md)对应门禁（推荐直接运行 `./scripts/prod-check.sh`，发版前加 `--release`）：

```bash
cargo fmt --all -- --check
cargo clippy --workspace --lib --bins --locked -- -D warnings
cargo clippy --workspace --all-targets --locked -- -D warnings
cargo test --workspace --locked
```

涉及 `crates/admin/web`、`bridges/im-bridge`、`sdk/python/` 或 `plugins/` 时，同步执行：

```bash
(cd crates/admin/web && pnpm run typecheck && pnpm run test:unit && pnpm run build && pnpm audit --prod)
(cd bridges/im-bridge && pnpm run typecheck && pnpm run build && pnpm run test:unit && pnpm audit --prod)
python3 -O -m py_compile sdk/python/silian_mcp/*.py plugins/examples/hello-sidecar/server.py
```

遇到失败，保留最小输入和失败断言，定位后重跑定向用例和受影响的整体验证。外部依赖或环境阻塞时，记录具体命令、原因、已取得的证据和未证实的行为。离线验证使用合成数据、临时目录和回放 provider。隔离账号及生产验证各自记录环境和结果。

## 提交与判定

需要书面交接时，由 test 维护本任务的 `test.md`，位置和内容见[职责交接文档](../../AGENTS.md#职责交接文档)。

test 按[共用提交规则](../../AGENTS.md#各职责的-git-提交)提交新增或修正的用例、fixture 和需入库的证据。交接注明契约与实现提交、测试版本、环境、命令和逐项观察值。用于复现缺陷的提交注明预期失败的断言。

| 验证结果 | 下一步 |
| --- | --- |
| 必验项全部通过 | 将已验证的提交范围和证据交给 review。 |
| 实现偏离明确的预期 | 附最小输入、预期与实际结果退给 dev。拿到修复提交后，重跑原失败用例及受影响的回归检查。 |
| 验收条件有歧义 | 将有分歧的输入和可能结果退给 plan。按确认的契约核对实现、调整断言并复验。 |
| 用例或断言有误 | test 对照契约修正、提交并复跑，记录修正依据。 |
| 必验项因环境或权限待验 | 记录受阻命令、缺少的条件和恢复步骤；需要人提供条件时按入口的[人在回路](../../AGENTS.md#人在回路)处理，条件具备后补验。 |
