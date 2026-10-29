# Deployment

## 2026-10-15 待审上线

`scripts/deploy-oci-2026-10-15.sh` 从本机工作区使用 cargo-zigbuild + Zig 构建 aarch64-unknown-linux-gnu（默认 glibc 下限 2.28），支持 --build-only 与显式 --deploy。上线时校验 SHA-256，保存带时间戳的二进制备份，原子替换两份程序，仅重启 gewe-skill-memory.service；健康接口和认证只读查询失败时恢复备份再验收。不会修改 systemd/定时器、发布版本或部署 edge。

MIME 回填单独使用 --mime-dry-run / --mime-apply；apply 前先 dry-run，普通上线不执行。定向附件 repair 需要新版 Worker，OCI 脚本不能替代 edge 上线。脚本必须经负责人放行再执行，本次仅本机编译与语法检查；完整交付说明见根目录 DELIVERY-2026-10-15.md。

## 2026-10-27 发送能力上线

发送需要三处更新，均须负责人放行后执行：

1. edge：新增 `/admin/outbox` 与公开的 `/outbox/…`，cron 增加过期清理，无需新的 secret、绑定或迁移。

   ```bash
   cd apps/gewe-skill-edge && npm ci && npm run check && npm test
   npx wrangler deploy --config wrangler.production.local.jsonc
   ```

2. 服务器工具：`ffmpeg`、`ffprobe`（发行版包即可，语音转码与视频时长、缩略图用），以及 `rust-silk`（GitHub release 资产 aarch64-unknown-linux-gnu）：

   ```bash
   v=v0.1.4; a=rust-silk-aarch64-unknown-linux-gnu.tar.xz
   curl -fsSLO "https://github.com/Wangnov/rust-silk/releases/download/$v/$a"
   curl -fsSLO "https://github.com/Wangnov/rust-silk/releases/download/$v/$a.sha256"
   echo "$(cut -d' ' -f1 "$a.sha256")  $a" | sha256sum -c - && tar -xJf "$a"
   sudo install -m 0755 rust-silk-aarch64-unknown-linux-gnu/rust-silk /usr/local/bin/rust-silk
   command -v rust-silk ffmpeg ffprobe
   ```

   路径不在 PATH 时用 `GEWE_SKILL_SILK_BIN`、`GEWE_SKILL_FFMPEG_BIN`、`GEWE_SKILL_FFPROBE_BIN` 指定。

3. CLI：`scripts/deploy-oci-2026-10-15.sh --build-only` 交叉编译后，经放行再 `--deploy`。远端 env 已有 GeWe token、app id、edge URL 与管理 token，发送直接复用；发送记录默认写在同步游标同目录的 `sent.jsonl`，可用 `GEWE_SKILL_SENT_LOG` 改。

3. Cloudflare 区域如开着浏览器完整性检查（Browser Integrity Check），GeWe 发视频时取缩略图用的客户端会在到达 Worker 之前被拦（`wrangler tail` 看不到请求，GeWe 只报“发送视频异常”）。为 edge 域名加一条配置规则，只对 `/outbox/` 关闭该检查，例如表达式 `(http.host eq "<edge 域名>" and starts_with(http.request.uri.path, "/outbox/"))`，动作 `set_config`，`bic: false`。外发链接有签名和过期时间，影响面限于这个路径。2026-10-27 实测：图片、视频文件本身由 Go 客户端拉取不受影响，视频缩略图须走这条规则；缩略图还须是 PNG。

edge 未上线时，需要暂存本机媒体的发送会报“edge 还没有 /admin/outbox”；文字、表情、名片、转发、撤回以及只给 URL 的图片、链接、小程序不依赖 edge。本机 `~/.local/bin/gewe` 需重新安装 `scripts/gewe.sh` 才能把本机文件经 stdin 上传。

## 2026-10-28 引用、聊天记录等发送

edge 新增只读的 `GET /admin/message-ids`（管理 token），给引用和聊天记录提供精确 NewMsgId，无需新 secret 或迁移；按上节命令重新部署 edge，再 `--deploy` 服务端 CLI。edge 未更新时这些子命令照常发送，只是 svrid 用记忆层的取整值（回执 `svrid_exact=false`）。本机包装命令识别了新的带值参数，需重新 `install -m 0755 scripts/gewe.sh ~/.local/bin/gewe`。

## 2026-10-28 无损消息 ID 与 appmsg 类型

顺序不能反：先 `scripts/deploy-oci-2026-10-15.sh --deploy` 上线记忆层与 CLI，再部署 edge（无迁移、无新 secret）。新记忆层收到旧 edge 的取整值时，再取整一次结果不变，key 一致；旧记忆层若先收到新 edge 的精确数字，会用全部数字拼 key，与 edge 的旧形式对不上，同步时产生重复消息。上线 edge 后确认新回调的 `new_msg_id` 是精确值、message_key 形态不变。之后做两项回补，`--apply` 前先给 SQLite 做一致性备份（sqlite3 backup API，放 `/opt/gewe-skill-memory/backups/`，目录 0700、文件 0600）：

```bash
gewe-skill --json maintenance reclassify-appmsg --dry-run
gewe-skill --json maintenance reclassify-appmsg --apply
gewe-skill --json maintenance backfill-exact-msg-ids --dry-run
gewe-skill --json maintenance backfill-exact-msg-ids --apply
```

本机包装命令识别了 `--app`、`--appid`、`--appname`，需重新 `install -m 0755 scripts/gewe.sh ~/.local/bin/gewe`。

## 2026-10-29 手机热点下的连接

手机热点到 OCI 往返 0.3 至 1 秒、丢包约四分之一，一次 SSH 握手 6 到 10 秒，原来 8 秒的连接超时时通时断。本机包装命令改为：连接超时默认 25 秒（`GEWE_SSH_CONNECT_TIMEOUT`）；复用连接，套接字在 `~/.ssh/cm/gewe-%C`，空闲 10 分钟后关闭（`GEWE_SSH_MUX=0` 关闭复用）；连上之前的失败自动重试一次，远端命令开始后的失败不重试，发送不会重复。实测热点下首次约 20 秒，之后每次 3 至 5 秒。服务端不变，只需重新 `install -m 0755 scripts/gewe.sh ~/.local/bin/gewe`。

## 2026-10-29 语音转写后台回补

10-24 起 codex-asr 容器里的 Codex 登录副本过期，回补每轮 20 条失败 19 条，日志只有计数，五天后才发现。服务器已加登录自动同步（见 my-server 的 us-oci-sjc-01 changelog）。记忆服务的回补同时改为：

- 只挑回看窗口内还没转成的语音，最新的优先：没有转写记录的，或失败已过重试间隔的。原来每轮扫最新 20 条，已失败的每 5 分钟重打一遍，更早的永远轮不到。
- 上游拒收（`asr_http_4xx`，如 silk 解码失败）算永久失败，不再自动重试，要手动 `voice transcribe --force`；401、408、429 仍按暂时失败重试。
- 一条失败是上游登录失效时，这一轮停下，不再逐条打过去。
- 有失败时按 warn 记录，带 `reasons`（如 `asr_auth=1 asr_rejected=2`）和第一条原文前 300 字的 `sample`。

新增环境变量：`GEWE_SKILL_ASR_BACKGROUND_RETRY_SECONDS`（默认 21600）、`GEWE_SKILL_ASR_BACKGROUND_LOOKBACK_DAYS`（默认 14）。不改表结构，无需迁移；部署即替换 `gewe-skill-memory` 并重启服务。按 10-29 生产数据估算，上线后首轮候选 40 条，两轮补完。

10-29 05:40 UTC 已用 `GEWE_DEPLOY_PREBUILT=1 scripts/deploy-oci-2026-10-15.sh --deploy` 上线（只换了记忆服务，CLI 与 0f5e288 相同），首轮 scanned=20 transcribed=20 failed=0。

## Edge

`apps/gewe-skill-edge` runs on Cloudflare Workers.

Required Cloudflare resources:

- D1 database
- R2 bucket
- Queue for attachment downloads
- Worker secrets: `GEWE_TOKEN`, `CALLBACK_SECRET`, `ADMIN_API_KEY`

Copy `.dev.vars.example` for local development and set production secrets through Wrangler.

## Memory

`crates/gewe-skill-memory` is a Rust service intended to run on a small VPS or home server.

On an OCI-style Linux host, install or update from GitHub Release assets:

```bash
sudo GEWE_SKILL_VERSION=v0.1.18 scripts/install-oci-memory-release.sh
```

This installs `gewe-skill-memory`, `gewe-skill`, the service unit, and the recommended sync/maintenance timers without compiling on the server.

Recommended environment:

```bash
GEWE_SKILL_DATABASE_URL='sqlite:/opt/gewe-skill-memory/data/gewe-skill-memory.sqlite?mode=rwc'
GEWE_SKILL_LISTEN='127.0.0.1:8788'
GEWE_SKILL_WRITE_TOKEN='replace-with-random-write-token'
GEWE_SKILL_READ_TOKEN='replace-with-random-read-token'
GEWE_SKILL_ATTACHMENT_DIR='/opt/gewe-skill-memory/data/attachments'
GEWE_SKILL_GEWE_BASE_URL='http://api.geweapi.com'
GEWE_SKILL_GEWE_APP_ID='replace-with-gewe-app-id'
GEWE_SKILL_GEWE_TOKEN='replace-with-gewe-token'
```

Put Caddy, Nginx, Cloudflare Tunnel, or Tailscale in front of the service depending on your threat model.

## Pull sync from edge

When the memory service is not publicly reachable, run pull sync on the server instead of pushing from Cloudflare Workers:

```bash
gewe-skill --json sync edge
gewe-skill --json sync attachments
gewe-skill --json sync attachment-backfill
gewe-skill --json sync chatroom-events
```

The systemd timer templates under `crates/gewe-skill-memory/deploy/` keep raw callbacks, chatroom snapshots/events, attachment bytes, and recent identity data synchronized into memory. The five-minute attachment timer runs `sync attachments`, which only pulls completed files by cursor and is cheap on D1. A separate daily timer runs `sync attachment-backfill`, which scans stored messages for media without download jobs; keep it daily because it is a full `messages` scan on D1. Requeueing pending or stale jobs is handled by the edge Worker's own `*/10 * * * *` cron, so timers do not need `attachment-requeue`. Reserve `sync attachment-repair` for on-demand Agent use: it calls `/admin/stats` twice for a before/after report, and each call counts every row in every table.

## Identity refresh

The memory service can also call GeWe read-only APIs to build a durable identity index:

```bash
gewe-skill --json identity refresh --recent-chatrooms 20
gewe-skill --json identity refresh --chatroom-id '<chatroom_id>'
gewe-skill --json identity resolve --q '<group or member name>'
gewe-skill --json maintenance identity-backfill --event-limit 500 --max-chatrooms 10 --max-wxids 100
```

Keep GeWe credentials only in the memory service environment. Agent runtimes should call `gewe-skill` through the local memory API instead of calling GeWe directly.

Prefer bounded maintenance over broad polling. `identity-backfill` scans recent chatroom events, refreshes only the related chatrooms, then refreshes only still-missing wxids.
