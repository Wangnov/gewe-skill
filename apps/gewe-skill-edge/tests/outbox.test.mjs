import assert from "node:assert/strict";
import test from "node:test";
import worker from "../src/index.ts";

// 内存版 R2：只实现外发目录用到的 put/get/head/delete/list；token 与文件均为测试数据。
function fixture(extra = {}) {
  const objects = new Map();
  const pending = [];
  const describe = (key, entry) => ({ key, size: entry.bytes.byteLength, uploaded: entry.uploaded, httpMetadata: entry.httpMetadata, customMetadata: entry.customMetadata });
  const bucket = {
    async put(key, body, options = {}) {
      objects.set(key, { bytes: new Uint8Array(await new Response(body).arrayBuffer()), uploaded: new Date(), httpMetadata: options.httpMetadata || {}, customMetadata: options.customMetadata || {} });
    },
    async get(key) {
      const entry = objects.get(key);
      return entry ? { ...describe(key, entry), body: new Response(entry.bytes).body } : null;
    },
    async head(key) {
      const entry = objects.get(key);
      return entry ? describe(key, entry) : null;
    },
    async delete(keys) {
      for (const key of [keys].flat()) objects.delete(key);
    },
    async list({ prefix = "", limit = 1000, cursor } = {}) {
      const keys = [...objects.keys()].filter((key) => key.startsWith(prefix)).sort();
      const start = cursor ? Number(cursor) : 0;
      const page = keys.slice(start, start + limit);
      const next = start + page.length;
      return { objects: page.map((key) => describe(key, objects.get(key))), truncated: next < keys.length, cursor: String(next) };
    }
  };
  const empty = { bind() { return this; }, async first() { return null; }, async all() { return { results: [] }; }, async run() { return { success: true }; } };
  const env = {
    ADMIN_API_KEY: "test-admin", CALLBACK_SECRET: "test-callback", MAX_ATTACHMENT_BYTES: "64",
    RAW_BUCKET: bucket, DB: { prepare() { return { ...empty }; } }, ATTACHMENT_QUEUE: { async send() {} },
    ...extra
  };
  return { env, objects, ctx: { waitUntil(promise) { pending.push(Promise.resolve(promise)); } }, pending };
}

function request(f, path, { method = "GET", body, token = "test-admin", type } = {}) {
  const headers = {};
  if (token) headers.authorization = `Bearer ${token}`;
  if (type) headers["content-type"] = type;
  return worker.fetch(new Request(`https://edge.example.test${path}`, { method, body, headers }), f.env, f.ctx);
}

async function stage(f, name, bytes, query = "") {
  const response = await request(f, `/admin/outbox?name=${encodeURIComponent(name)}${query}`, { method: "PUT", body: bytes, type: "image/png" });
  assert.equal(response.status, 200);
  return response.json();
}

test("外发目录：上传后用签名链接公开读取，保留类型并禁止缓存", async () => {
  const f = fixture();
  const bytes = new Uint8Array([137, 80, 78, 71, 1, 2, 3]);
  const staged = await stage(f, "../../截图 v1.png", bytes);
  assert.match(staged.key, /^outbox\/[0-9a-f-]{36}\/v1\.png$/);
  assert.equal(staged.size, bytes.length);
  assert.equal(staged.sha256.length, 64);
  const url = new URL(staged.url);
  assert.equal(url.origin, "https://edge.example.test");
  assert.equal(url.search, "");
  assert.ok(url.pathname.endsWith("/v1.png"));
  assert.equal(f.objects.get(staged.key).customMetadata.expiresAt, url.pathname.split("/")[3]);

  const response = await worker.fetch(new Request(staged.url), f.env, f.ctx);
  assert.equal(response.status, 200);
  assert.deepEqual(new Uint8Array(await response.arrayBuffer()), bytes);
  assert.equal(response.headers.get("content-type"), "image/png");
  assert.equal(response.headers.get("content-length"), String(bytes.length));
  assert.equal(response.headers.get("cache-control"), "no-store");

  const head = await worker.fetch(new Request(staged.url, { method: "HEAD" }), f.env, f.ctx);
  assert.equal(head.status, 200);
  assert.equal(head.headers.get("content-length"), String(bytes.length));
});

test("外发目录：篡改签名、过期时间或路径一律 403，签名有效但对象已删返回 404", async () => {
  const f = fixture();
  const staged = await stage(f, "a.png", new Uint8Array([1, 2, 3]));
  const url = new URL(staged.url);
  const variants = [
    staged.url.replace(/\/([0-9a-f])([0-9a-f]{63})\//, (_match, first, rest) => `/${first === "0" ? "1" : "0"}${rest}/`),
    staged.url.replace(/\/(\d{1,12})\//, (_match, e) => `/${Number(e) + 60}/`),
    staged.url.replace("/a.png", "/b.png"),
    `${url.origin}/outbox/${staged.key.split("/")[1]}/a.png`,
    staged.url.replace(/\/outbox\/[0-9a-f-]{36}\//, "/outbox/not-a-uuid/")
  ];
  for (const variant of variants) {
    assert.equal((await worker.fetch(new Request(variant), f.env, f.ctx)).status, 403, variant);
  }
  f.objects.delete(staged.key);
  assert.equal((await worker.fetch(new Request(staged.url), f.env, f.ctx)).status, 404);
});

test("外发目录：链接过期后 403，ttl 默认 600 秒且最多一天", async (t) => {
  const f = fixture();
  t.mock.timers.enable({ apis: ["Date"], now: Date.parse("2026-10-27T00:00:00Z") });
  const staged = await stage(f, "a.png", new Uint8Array([1]));
  assert.equal(staged.expires_at, "2026-10-27T00:10:00.000Z");
  const longest = await stage(f, "b.png", new Uint8Array([1]), "&ttl=999999");
  assert.equal(longest.expires_at, "2026-10-28T00:00:00.000Z");
  assert.equal((await worker.fetch(new Request(staged.url), f.env, f.ctx)).status, 200);
  t.mock.timers.setTime(Date.parse("2026-10-27T00:10:00Z"));
  assert.equal((await worker.fetch(new Request(staged.url), f.env, f.ctx)).status, 403);
});

test("外发目录：上传与删除都要管理 token，删除只认 outbox/ 前缀", async () => {
  const f = fixture();
  assert.equal((await request(f, "/admin/outbox?name=a.png", { method: "PUT", body: new Uint8Array([1]), token: null })).status, 401);
  assert.equal((await request(f, "/admin/outbox?name=a.png", { method: "PUT", body: new Uint8Array([1]), token: "wrong" })).status, 401);
  const staged = await stage(f, "a.png", new Uint8Array([1]));
  assert.equal((await request(f, `/admin/outbox?key=${encodeURIComponent(staged.key)}`, { method: "DELETE", token: null })).status, 401);
  f.objects.set("raw/keep.json", { bytes: new Uint8Array([1]), uploaded: new Date(), httpMetadata: {}, customMetadata: {} });
  for (const key of ["raw/keep.json", "outbox/../raw/keep.json", `${staged.key}/x`, "outbox/"]) {
    assert.equal((await request(f, `/admin/outbox?key=${encodeURIComponent(key)}`, { method: "DELETE" })).status, 400, key);
  }
  assert.ok(f.objects.has("raw/keep.json"));
  const deleted = await request(f, `/admin/outbox?key=${encodeURIComponent(staged.key)}`, { method: "DELETE" });
  assert.equal(deleted.status, 200);
  assert.ok(!f.objects.has(staged.key));
  assert.equal((await worker.fetch(new Request(staged.url), f.env, f.ctx)).status, 404);
});

test("外发目录：超过 MAX_ATTACHMENT_BYTES 返回 413，空文件返回 400", async () => {
  const f = fixture();
  assert.equal((await request(f, "/admin/outbox?name=a.bin", { method: "PUT", body: new Uint8Array(65) })).status, 413);
  assert.equal((await request(f, "/admin/outbox?name=a.bin", { method: "PUT", body: new Uint8Array(0) })).status, 400);
  assert.equal(f.objects.size, 0);
});

test("cron 只清理已过期的外发对象，不碰其他前缀，每轮扫描有上限", async (t) => {
  const f = fixture({ OUTBOX_SWEEP_LIMIT: "3" });
  t.mock.timers.enable({ apis: ["Date"], now: Date.parse("2026-10-27T00:00:00Z") });
  const expired = await stage(f, "old.png", new Uint8Array([1]), "&ttl=60");
  const fresh = await stage(f, "new.png", new Uint8Array([1]), "&ttl=3600");
  f.objects.set("raw/keep.json", { bytes: new Uint8Array([1]), uploaded: new Date(), httpMetadata: {}, customMetadata: { expiresAt: "1" } });
  t.mock.timers.setTime(Date.parse("2026-10-27T00:05:00Z"));
  await worker.scheduled({ cron: "*/10 * * * *" }, f.env, f.ctx);
  await Promise.all(f.pending);
  assert.ok(!f.objects.has(expired.key));
  assert.ok(f.objects.has(fresh.key));
  assert.ok(f.objects.has("raw/keep.json"));

  for (let i = 0; i < 5; i += 1) await stage(f, `bulk-${i}.png`, new Uint8Array([1]), "&ttl=1");
  t.mock.timers.setTime(Date.parse("2026-10-27T00:10:00Z"));
  await worker.scheduled({ cron: "*/10 * * * *" }, f.env, f.ctx);
  await Promise.all(f.pending);
  const bulkLeft = () => [...f.objects.keys()].filter((key) => key.includes("/bulk-")).length;
  // 3 个扫描名额里可能有一个落在未过期的对象上，所以这一轮删掉 2 到 3 个。
  assert.ok(bulkLeft() >= 2 && bulkLeft() <= 3, `剩余 ${bulkLeft()}`);
  for (let i = 0; i < 3; i += 1) await worker.scheduled({ cron: "*/10 * * * *" }, f.env, f.ctx);
  await Promise.all(f.pending);
  assert.equal(bulkLeft(), 0);
  assert.ok(f.objects.has(fresh.key));
});

test("精确消息 ID：按 message_key 从原始回调取 NewMsgId，单条 GET 与批量 POST", async () => {
  const seen = [];
  const rows = {
    "v1:test-app:7317561334662515000": `{"Appid":"test-app","Data":{"MsgId":1032484822,"NewMsgId":7317561334662515389,"CreateTime":1789756303}}`,
    "v1:test-app:12345678901234567000": `{"Appid":"test-app","Data":{"MsgId":{"i64":"7"},"NewMsgId":12345678901234567890,"CreateTime":1}}`,
    "v1:test-app:8": `{"Appid":"test-app","Data":{"NewMsgId":7.3e+18}}`
  };
  const db = {
    prepare(sql) {
      return {
        bind(...values) { seen.push({ sql, values }); this.values = values; return this; },
        async all() { return { results: this.values.filter((key) => key in rows).map((key) => ({ dedupe_key: key, event_json: rows[key] })) }; }
      };
    }
  };
  const f = fixture({ DB: db });
  const key = "v1:test-app:7317561334662515000";
  const found = await request(f, `/admin/message-ids?message_key=${encodeURIComponent(key)}`);
  assert.equal(found.status, 200);
  assert.deepEqual(await found.json(), { ok: true, message_key: key, new_msg_id: "7317561334662515389", msg_id: "1032484822", create_time: 1789756303 });
  assert.match(seen[0].sql, /event_json FROM raw_events WHERE dedupe_key IN \(\?\)/);
  assert.equal((await request(f, "/admin/message-ids?message_key=v1:test-app:1")).status, 404);
  assert.equal((await request(f, "/admin/message-ids")).status, 400);
  assert.equal((await request(f, `/admin/message-ids?message_key=${encodeURIComponent(key)}`, { token: null })).status, 401);
  // 浮点写法不是 ID，原样跳过。
  assert.equal((await (await request(f, "/admin/message-ids?message_key=v1:test-app:8")).json()).new_msg_id, null);

  const keys = [...Object.keys(rows), "v1:test-app:404"];
  const batch = await request(f, "/admin/message-ids", { method: "POST", body: JSON.stringify({ message_keys: keys }), type: "application/json" });
  assert.equal(batch.status, 200);
  const result = await batch.json();
  assert.deepEqual(result.missing, ["v1:test-app:404"]);
  assert.deepEqual(result.items.map((item) => [item.message_key, item.new_msg_id, item.msg_id]), [
    [key, "7317561334662515389", "1032484822"],
    ["v1:test-app:12345678901234567000", "12345678901234567890", "7"],
    ["v1:test-app:8", null, null]
  ]);
  const tooMany = Array.from({ length: 101 }, (_, index) => `v1:test-app:${index}`);
  assert.equal((await request(f, "/admin/message-ids", { method: "POST", body: JSON.stringify({ message_keys: tooMany }), type: "application/json" })).status, 400);
  assert.equal((await request(f, "/admin/message-ids", { method: "POST", body: "{", type: "application/json" })).status, 400);
});
