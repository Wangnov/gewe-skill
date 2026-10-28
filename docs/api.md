# API

推荐 Agent 用 `gewe query messages ... --format text`，HTTP API 是 gewe-skill-memory 的底层协议；包装命令通过 SSH 加载远端认证，token 不复制到本机。

## 认证与路由

Bearer 读 token 保护消息、身份、附件、语音查询；identity refresh 只更新本地缓存，不写微信。write 路由、SNS fetch 和 ASR 操作需要写 token。GET /healthz 无需认证。

```text
POST /write/events
POST /write/raw-events
POST /write/attachments
POST /write/chatroom-events
POST /write/maintenance/attachment-mime
POST /write/maintenance/reclassify-appmsg
POST /write/maintenance/exact-msg-ids/candidates
POST /write/maintenance/exact-msg-ids
POST /api/sns/fetch
POST /api/voice/transcribe
POST /api/voice/warm
GET  /api/messages
GET  /api/messages/recent
GET  /api/messages/search
GET  /api/messages/{message_key}/context
GET  /api/conversations
GET  /api/identity/resolve
GET  /api/identity/profile
POST /api/identity/refresh
GET  /api/attachments/recent
POST /api/attachments/by-message-keys
POST /api/attachments/by-job-keys
GET  /api/attachments/{sha256}/download
GET  /api/voice
POST /api/voice/by-message-keys
GET  /api/sns/posts
GET  /api/maintenance/status
GET  /api/chatrooms/{chatroom_id}/snapshots
GET  /api/chatrooms/{chatroom_id}/events
GET  /api/chatrooms/{chatroom_id}/system-events
```

## 消息窗口

GET /api/messages 支持群聊和私聊。

| 参数 | 含义 |
| --- | --- |
| conversation_id | 精确群 ID 或私聊 wxid。 |
| sender_wxid | 精确发送者。 |
| q | 文本或消息 JSON/XML 子串。 |
| kind | text、image、quote、voice、file 等，不区分大小写。 |
| direction | incoming、outgoing；省略则两者。 |
| dm | true 时只查私聊。 |
| after / before | 带时区 RFC3339 接收时间，包含 after、不含 before，按实际时刻比较。 |
| cursor | 返回的 cursor 原样透传；旧 RFC3339 时间游标仍接受。 |
| limit | 默认 50，限制 1–200。 |
| order | 默认 desc 返回最新 N 条，asc 返回最早 N 条。 |

**带 after 仍默认选范围内最新 N 条**，默认排序不变。时间、筛选和分页基于 received_at，不使用 wechat_created_at；回调延迟可使二者不同。

JSON 保留 items 与 next_cursor，增加 pagination：order、selection（latest/earliest）、time_basis（received_at）、returned、start_at/end_at、has_more、has_earlier/has_later、earlier_cursor/later_cursor。最后一页 next_cursor=null。has_more 是当前方向是否有下一页；双向标志是同一筛选范围内、当前页以外是否还有消息，不表示整个会话的历史完整性。更早用 order=desc 加 earlier_cursor，更晚用 order=asc 加 later_cursor，保留原筛选。游标由接收时间和行 ID 区分相同时间戳的消息，调用方应视为不透明字符串。

上下文保留 before、anchor、after、message_key，增加 pagination，selection=context；找不到 anchor 仍返回空上下文。

```bash
gewe query messages --conversation '测试好友' --dm --after '2026-10-13T00:00:00+08:00' --format text
gewe messages list --conversation-id 'wxid_test_friend' --order asc --format text
gewe messages search --q '关键词' --conversation-id 'test_group@chatroom' --format text
gewe messages context --message-key '<message_key>' --before 5 --after 5 --format text
```

query messages、messages list/search/context 支持 format=text，每条一行，使用有效显示名和简短非文本标记，群系统 XML 显示人话。默认时区 Asia/Shanghai，timezone 优先于 TZ。末行汇总范围、排序、双向翻页和附件缺失；缺失指应有附件但无存储记录的消息，关闭查询时显示未检查。默认 JSON 不删除字段，compact 仅移除消息 raw_content、msg_source。

## 身份解析

GET /api/identity/resolve?q=...&limit=10 搜索当前/历史群名、联系人备注/昵称/别名、群名片、群昵称和引用别名。候选按实体合并，同一人或群只出现一次；source 保留，新增 sources、chatroom_ids、matched_aliases 数组。

CLI 会话解析先选群名精确命中；其余情况下，命中好友且存在对应私聊时优先私聊。dm 只接受已有私聊；未命中返回 ok=false、executed=false、error=dm_conversation_unresolved 和可读 hint。

GET /api/identity/profile?wxid=...&chatroom_id=... 返回 effective_display_name、来源和新鲜度。优先联系人备注、群名片、群昵称、联系人昵称、别名。组合查询保留 speakers.by_wxid，增加 speakers.by_conversation 适配跨群名片；历史 v2 私聊缺少 sender_wxid 时显示查询用 from_user 回退，原消息 JSON 不改写。

## 附件与语音

POST /api/attachments/by-message-keys 请求 `{"message_keys":["<message_key>"]}`，返回对应消息全部附件；by-job-keys 同理使用 job_keys。POST /api/voice/by-message-keys 使用同一形状，只返回这些消息中的语音和转写，避免读取无关窗口。每次最多处理 1000 个消息键。

下载底层仍为 GET /api/attachments/{sha256}/download。CLI 做精确消息键查询，一条消息多附件时必须 index=N（从 1 开始）选择；attachments list --message-key 不再过滤全局最近清单。

```bash
gewe attachments download --message-key '<message_key>' -o ./附件.jpg
gewe attachments download --message-key '<message_key>' --index 1 -o - > ./附件.jpg
gewe sync attachment-repair --message-key '<message_key>' --wait-seconds 180
```

stdout 下载不夹 JSON，校验 SHA-256；包装命令将指定文件写到本机，失败不覆盖已有文件。直接 CLI 普通文件保存仍返回 JSON 报告。

定向 repair 调用新版 edge 的 POST /admin/repair-attachment?message_key=...，轮询按消息过滤的 /admin/attachments、/admin/download-jobs，并下载写回 memory。只补建/重排目标消息任务，保护活跃 processing 租约、已完成任务和不可下载终态；不调用全局 stats/backfill/requeue、不改全局同步游标。默认总等待 180 秒，允许 1–600 秒；超时 ok=false、status=timeout，edge 任务继续。CLI 与 memory 必须共享 attachment_dir。

## MIME 与回填

memory 入库、附件查询和下载响应按头部识别 JPEG/PNG/GIF/WebP/MP4/SILK/AMR/PDF/ZIP。魔数覆盖缺失、通用、拼写错误或矛盾的上游 MIME；未知魔数保留有效值，octst-stream 规范为 octet-stream。ZIP 容器不细分办公文档。edge 新下载也检查文件头，重放已读块后继续流式存 R2。

消息 ID 与 message_key：`new_msg_id`、`msg_id` 是十进制字符串。2026-10-28 起 edge 无损解析回调，`POST /write/raw-events` 请求带 `"lossless_ids": true` 时记忆层把 `new_msg_id` 标为 `new_msg_id_exact=true`；不带时，只有能证明没被取整的值（不超过 2^53，或与自身取整形式不同）才标 true。message_key 仍按旧算法用取整后的 ID 生成，是不透明的历史标识，不要从中解析 ID。

POST /write/maintenance/reclassify-appmsg 受写 token 保护，请求 `{"dry_run":true,"after_id":0,"limit":2000}`，默认 dry_run=true。按 ID 分批读 kind 属于 appmsg 系的消息，`msg_type` 49 的按 appmsg 直接子节点 `<type>` 重算 `appmsg_type` 与 kind，报告 scanned、changed、`changes`（形如 `AppMsg/1 -> Quote/57` 的计数）、samples、next_after_id；应用时同时改 `kind` 列与 message_json，并发改过的行跳过计入 concurrent_updates。

POST /write/maintenance/exact-msg-ids/candidates 请求 `{"since":"<ISO 时间>","after_id":0,"limit":500}`，返回 since 之后 `new_msg_id_exact` 不为 true 的 v1/v2 消息。POST /write/maintenance/exact-msg-ids 请求 `{"dry_run":true,"items":[{"message_key","new_msg_id","msg_id"}]}`：只有精确值取整后等于已存值时才写入 `new_msg_id`、`msg_id` 并标 exact，message_key 不变；`counts` 里有 updated、already_exact、mismatched、not_found、no_exact_id、concurrent_update。CLI 串起候选、edge 批量查询与写回：

```bash
gewe maintenance reclassify-appmsg --dry-run
gewe maintenance reclassify-appmsg --apply
gewe maintenance backfill-exact-msg-ids --dry-run   # 默认看 31 天，--days 可改
gewe maintenance backfill-exact-msg-ids --apply
```

POST /write/maintenance/attachment-mime 受写 token 保护，请求 `{"dry_run":true,"after_id":0,"limit":200}`，默认 dry_run=true。按 ID 分批读前 64 字节，报告 scanned、changed、missing_files、changes、next_after_id；应用时事务内同时更新 MIME 列和 attachment_json。缺失文件跳过计数。若同步任务并发更新了记录，回填跳过并计入 concurrent_updates，不覆盖新元数据；可再次运行。CLI 自动遍历所有批次：

```bash
gewe maintenance attachment-mime-backfill --dry-run
gewe maintenance attachment-mime-backfill --apply
```

读取修正不写数据库，启动不自动回填。定向补拉依赖新版 edge；OCI 脚本不部署 Worker、不自动回填。

## 朋友圈 / SNS

POST /api/sns/fetch 根据 contact 模糊解析，或使用 target_wxid，分页读 GeWe contactsSnsList 后保存；支持 after/before、limit、max_pages、decrypt。GET /api/sns/posts 查询已存内容，支持 target_wxid、q、after/before、cursor、limit、order。

仅 contactsSnsList 返回的朋友圈可以入库。微信主页可见的置顶项如果接口未返回，会报告来源限制；不能据空结果断言没有朋友圈。snsDetails 需要已知 snsId，不能恢复从未出现在列表中的内容。

```bash
gewe sns fetch --contact '测试好友' --limit 50
gewe sns export --contact '测试好友' --limit 50 -o ./朋友圈.md --format markdown
gewe sns export --no-refresh --target-wxid 'wxid_test_friend' -o - --format jsonl
```

sns export 默认刷新再导出，no-refresh 只导出已存记录；`-o -` 为纯文档 stdout，gewe 将指定输出路径落到本机。

## 发送

`gewe-skill send <kind> <to> …` 直接调用 GeWe `/gewe/v2/api/message/*`（头 `X-GEWE-TOKEN`，请求体注入 `appId`，`ret==200` 才算成功），不经过 memory 写接口；memory 只用于收件人解析和读取待转发消息。

| 子命令 | GeWe 接口 | 说明 |
| --- | --- | --- |
| text | postText | 内容或 `-`（stdin）；群里 `--at`（可重复）、`--at-all` 填 ats，正文缺 `@名字` 时自动前置 |
| file | postFile | 路径或 `-`；`--name` 为显示文件名，stdin 时必填 |
| image | postImage | 路径、`-` 或 http(s) URL（URL 原样透传，不暂存） |
| voice | postVoice | SILK 直接发，时长取 `--duration-ms` 或按 20 ms/包估算；其他音频经 ffmpeg 转 24 kHz 单声道 PCM，再 `rust-silk encode --tencent`；超过 60 秒报错，`--truncate` 截前 60 秒 |
| video | postVideo | ffprobe 取时长（秒，向上取整）；无 `--thumb` 时 ffmpeg 截一帧 JPEG，长边不超过 480 |
| emoji | postEmoji | `--md5 --size`，或 `--from-message` 从已存表情消息取 md5 与 len |
| link | postLink | `--url --title [--desc] --thumb` |
| card | postNameCard | 名片对象为 wxid 或好友名；nickName 默认取对方微信昵称（不用备注），可 `--nickname` |
| miniapp | postMiniApp | `--mini-app-id --user-name --title --page-path --display-name --cover` |
| miniapp `--from-message` | postMiniApp | 封面依次取 `--cover`、XML 里的 http 封面、GeWe downloadCdn 取回的原封面（暂存外发目录）、小程序图标；都取不到才发原节点（postAppMsg，手机封面会空白）。回执 `cover_source` |
| quote | postAppMsg（57） | `--message-key`（须同一会话）或 `--new-msg-id --quoted-text`；svrid 取 edge 精确值，回执带 `svrid_exact`、`quoted_type`、`text_len` |
| record | postAppMsg（19） | `--message-keys` 逗号分隔或重复，最多 100 条，`--title`；回执 `items` |
| music | postAppMsg（3） | `--title --url [--singer --audio-url --cover --app qq\|netease\|kugou\|kuwo --appid --appname]`，链接都须 http(s)；`--app` 写来源 appid，酷狗、酷我需 `--appid` |
| finder | postAppMsg（51） | `--from-message`，已存视频号分享或引用里的视频号 |
| location | postLocation | `--from-message`，或 `--lat --lng [--label --poi --scale]` |
| jielong | postAppMsg（53） | 群内；`--topic [条目…]` 新建，`--from-message K 一条` 追加 |
| appmsg | postAppMsg | appmsg 节点文件或 `-`，原样发送 |
| forward | forwardImage / forwardFile / forwardVideo / forwardUrl / forwardMiniApp / postText / postEmoji / postAppMsg / postLocation / postNameCard | 按已存消息自己的 appmsg 类型选择，复用原 XML，不重新上传；聊天记录、音乐、视频号、接龙发原节点，引用只发回复文字，定位与名片重建；小程序无封面链接时发原节点；转账、红包、礼物与未验证类型拒绝 |
| revoke | revokeMsg | `--last` 或 `--msg-id --new-msg-id --create-time --to` |

收件人：`wxid_*`、`gh_*`、`openim_*`、`*@openim`、`*@chatroom`、`filehelper` 视为 ID；其余调用 /api/identity/resolve。群名精确命中优先，其次精确命中的个人，都没有时要求候选唯一；`--group`、`--dm` 只在群或个人里选。不唯一或找不到时退出码 1，不发送，返回至多 5 个候选。

引用与聊天记录要被引消息的精确 NewMsgId：记忆层 `new_msg_id_exact=true` 时直接用 `new_msg_id`；否则 CLI 调 edge `GET /admin/message-ids?message_key=` 读 D1 回调原文中的精确值（保留 30 天），再取不到才用记忆层的取整值（回执 `svrid_exact=false`）。显示名用群名片、微信昵称，记忆层缺失时调 GeWe getBriefInfo；本号信息用 getProfile。这些只读调用在 `--dry-run` 时也会执行。类型细节见 [appmsg.md](appmsg.md)。

媒体暂存：CLI 用 edge 管理 token 调 `PUT /admin/outbox?name=&ttl=600` 拿签名 URL，填入 GeWe 请求，GeWe 返回后不论成败都 `DELETE /admin/outbox?key=`；漏删的对象由 edge 每 10 分钟的 cron 按过期时间清理。接口细节见 `apps/gewe-skill-edge/README.md`。

输出：默认一行紧凑 JSON `{"ok":true,"kind","to","to_wxid","msg_id","new_msg_id","create_time"}`，有文件时加 `name`、`bytes`；`--format text` 一行中文回执；`--dry-run` 输出 `dry_run`、`api` 和 `request`（暂存 URL 写 `<staged>`，不含 appId）。失败退出码 1，JSON 为 `{"ok":false,"kind","error"[,"candidates"]}`，text 模式错误写 stderr。

发送记录：每次成功追加一行 JSONL 到 `GEWE_SKILL_SENT_LOG`（默认同步游标文件同目录的 `sent.jsonl`，权限 0600），字段为 sent_at、kind、to、to_wxid、msg_id、new_msg_id、create_time 及 name、bytes、text_len、duration 等；不记文字内容。`revoke --last` 读最近一条，已撤回则报错；createTime 为 0 或空时用记录的发送时间。

环境变量：`GEWE_SKILL_GEWE_TOKEN`、`GEWE_SKILL_GEWE_APP_ID`、`GEWE_SKILL_GEWE_BASE_URL`（默认 http://api.geweapi.com）、`GEWE_SKILL_EDGE_URL`、`GEWE_SKILL_EDGE_ADMIN_TOKEN`、`GEWE_SKILL_SENT_LOG`、`GEWE_SKILL_SILK_BIN`（默认 rust-silk）、`GEWE_SKILL_FFMPEG_BIN`、`GEWE_SKILL_FFPROBE_BIN`。

