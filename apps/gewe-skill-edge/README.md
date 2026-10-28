# gewe-skill-edge

Cloudflare Workers edge ingest for `gewe-skill`.

## Responsibilities

- Receive GeWe callback events.
- Normalize V1/V2 callback payloads into a short-term D1 buffer.
- Persist complete raw callback JSON verbatim and downloaded attachments into R2.
- Queue attachment downloads through Cloudflare Queues.
- Keep only short TTL data at the edge; durable memory belongs to `gewe-skill-memory`.
- Expose admin export endpoints for pull-based snapshot, event, and attachment sync into `gewe-skill-memory`.
- Host a short-lived outbox so `gewe-skill send` can hand GeWe a public URL for files, images, voice, and video.

## Secrets

Create local `.dev.vars` from `.dev.vars.example` and set Cloudflare secrets for production:

- `GEWE_TOKEN`
- `CALLBACK_SECRET`
- `ADMIN_API_KEY`

Never commit real tokens or app identifiers.

Raw callbacks are intentionally stored without field redaction or length truncation. Treat D1,
R2, the admin export endpoint, and the durable memory service as part of the same trusted
security boundary.

## Sync model

The recommended production path is pull-based. Run `gewe-skill sync-edge` and `gewe-skill sync-edge-attachments` from the trusted memory server using `ADMIN_API_KEY`.

Direct push to `gewe-skill-memory` is supported only as an optional mode by setting both `MEMORY_API_URL` and `MEMORY_WRITE_TOKEN`. Avoid this unless you intentionally expose a hardened write endpoint for memory.

## 临时外发目录（outbox）

GeWe 的发送接口只接受可公网拉取的 URL，`gewe-skill send` 先把媒体暂存到 R2 的 `outbox/` 前缀，拿到签名链接后调用 GeWe，接口返回后立即删除。

```text
PUT    /admin/outbox?name=<文件名>&ttl=<秒>   管理 token；请求体为文件字节
GET    /outbox/<uuid>/<过期秒>/<签名>/<name>   公开；HEAD 同理（签名放路径里，链接以文件名结尾，GeWe 发视频取缩略图不认结尾带查询参数的链接）
DELETE /admin/outbox?key=outbox/<uuid>/<name>   管理 token
```

- PUT 保存原 Content-Type，大小上限沿用 `MAX_ATTACHMENT_BYTES`；`ttl` 默认 600 秒，最多 86400 秒；对象键为 `outbox/<uuid>/<安全化文件名>`（仅保留 ASCII 字母数字与 `._-`，保留扩展名），customMetadata 记 `expiresAt`。返回 `{ok, key, url, expires_at, size, sha256}`。
- 链接的 origin 取自上传请求，签名为 `hex(HMAC-SHA256(ADMIN_API_KEY, key + "\n" + e))`。GET/HEAD 用常量时间比较验签，签名不符或已过期统一返回 403，签名有效但对象已删返回 404；响应带 `Cache-Control: no-store`。
- DELETE 只接受 `outbox/` 前缀下符合格式的键，其他前缀返回 400。
- 每 10 分钟的 cron 列出 `outbox/` 并删除 `expiresAt` 已过的对象，每轮最多扫描 `OUTBOX_SWEEP_LIMIT`（默认 500）个，用来兜底发送端没删掉的对象。

## 精确消息 ID

```text
GET  /admin/message-ids?message_key=<message_key>   管理 token
POST /admin/message-ids  {"message_keys":[…]}        管理 token，一次最多 100 个
```

回调用无损解析：字符串外 16 位及以上的整数字面量先改成字符串再 `JSON.parse`，`new_msg_id`、`msg_id` 是精确十进制字符串；转发给记忆层时原文原样拼进请求（带 `"lossless_ids":true`），`/admin/export` 把这些整数写回数字字面量。message_key 仍是 `String(Number(NewMsgId))` 的旧形式（取整后），与历史数据逐字一致，是不透明标识。这个接口从 D1 `raw_events.event_json`（回调原文）无损解析出 `new_msg_id`、`msg_id` 与 `create_time`，供引用、聊天记录与记忆层的 `maintenance backfill-exact-msg-ids` 使用；批量版返回 `items` 与 `missing`。原文随 `RAW_EVENT_TTL_DAYS` 过期，单条找不到返回 404。

如果区域开着浏览器完整性检查，需为 `/outbox/` 加配置规则关闭它，否则 GeWe 取视频缩略图会被拦，见 `docs/deployment.md`。
