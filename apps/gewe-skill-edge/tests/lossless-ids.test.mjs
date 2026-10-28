import assert from "node:assert/strict";
import test from "node:test";

import worker, { appmsgOwnType, legacyIdentityField, normalizeCallback, parseJsonLossless, stringifyLossless } from "../src/index.ts";

// 全部为编造的测试数据。
const RECEIVED_AT = "2026-10-28T01:02:03.000Z";

function v1Text(newMsgId, content = "你好", extra = "") {
  return `{"TypeName":"AddMsg","Appid":"test-app","Wxid":"wxid_test","Data":{"MsgId":1032484822,"NewMsgId":${newMsgId},"MsgType":1,"FromUserName":{"string":"12345@chatroom"},"ToUserName":{"string":"wxid_test"},"Content":{"string":${JSON.stringify(content)}},"CreateTime":1789756303${extra}}}`;
}

// 旧实现：JSON.parse 后 String(number) 拼 message_key。
function oldKey(text) {
  const body = JSON.parse(text);
  const id = body.Data ? body.Data.NewMsgId : body.newMsgId;
  return `${body.Data ? "v1" : "v2"}:${body.Appid || body.appid}:${String(id)}`;
}

test("无损解析：字符串外 16 位及以上整数保留全部数字，其他值不变", () => {
  const text = `{"a":7317561334662515389,"b":-9223372036854775808,"c":[1,2.5,-3e+21,1234567890123456],"d":"x\\"7317561334662515389\\\\","e":{"f":123456789012345,"g":true,"h":null},"i":"\\u00007317561334662515389"}`;
  const value = parseJsonLossless(text);
  assert.equal(value.a, "7317561334662515389");
  assert.equal(value.b, "-9223372036854775808");
  assert.deepEqual(value.c, [1, 2.5, -3e21, "1234567890123456"]);
  assert.equal(value.d, "x\"7317561334662515389\\");
  assert.deepEqual(value.e, { f: 123456789012345, g: true, h: null });
  assert.equal(value.i, "\u00007317561334662515389");
  // 写回时恢复成数字字面量，与原文逐字相同。
  assert.equal(stringifyLossless(value), text);
  assert.equal(stringifyLossless(parseJsonLossless("[]")), "[]");
});

test("message_key 与旧实现逐字一致，new_msg_id 为精确值", () => {
  let next = 0x1234_5678_9abc_def0n;
  const ids = ["7317561334662515389", "9007199254740993", "9007199254740992", "1000000000000000", "18446744073709551615", "719161609822704469", "10001"];
  for (let i = 0; i < 3000; i += 1) {
    next = (next * 6364136223846793005n + 1442695040888963407n) % (1n << 64n);
    ids.push(String(next % 9_000_000_000_000_000_000n + 1_000_000_000_000_000n));
  }
  for (const id of ids) {
    const text = v1Text(id);
    const normalized = normalizeCallback(parseJsonLossless(text), RECEIVED_AT);
    assert.equal(normalized.dedupeKey, oldKey(text), id);
    assert.equal(normalized.newMsgId, id);
    assert.equal(normalized.msgId, "1032484822");
  }
  // v2：数字与字符串两种 newMsgId 都与旧实现相同。
  for (const literal of ["7317561334662515389", "\"7317561334662515389\""]) {
    const text = `{"appid":"test-app","wxid":"wxid_test","msgId":"1","newMsgId":${literal},"msgType":1,"fromUser":"wxid_a","toUser":"wxid_test","content":"hi"}`;
    const normalized = normalizeCallback(parseJsonLossless(text), RECEIVED_AT);
    assert.equal(normalized.dedupeKey, oldKey(text));
    assert.equal(normalized.newMsgId, "7317561334662515389");
  }
  // 包装值 {"i64": …} 同样按旧算法取整；JSON 字符串里的数字不取整。
  const wrapped = parseJsonLossless(`{"x":{"i64":987654321987654321},"y":{"i64":"987654321987654321"}}`);
  assert.equal(legacyIdentityField(wrapped, "x"), String(987654321987654321));
  assert.equal(legacyIdentityField(wrapped, "y"), "987654321987654321");
  // 没有任何 ID 时的兜底身份用的序列化文本也与旧实现一致。
  const noIds = `{"TypeName":"ModContacts","Appid":"test-app","Wxid":"wxid_test","Data":{"userName":{"string":"wxid_a"},"BitVal":7317561334662515389}}`;
  const fallback = normalizeCallback(parseJsonLossless(noIds), RECEIVED_AT).dedupeKey;
  assert.equal(fallback, `v1:test-app:${Date.parse(RECEIVED_AT)}:${JSON.stringify(JSON.parse(noIds)).slice(0, 2000)}`);
});

function callbackEnvironment() {
  const binds = [];
  const forwarded = [];
  const db = {
    prepare(sql) {
      return {
        bind(...values) { binds.push({ sql, values }); return this; },
        async run() { return { success: true }; },
        async first() { return sql.includes("SELECT id") ? { id: 1, duplicate_count: 0 } : null; },
        async all() { return { results: [] }; }
      };
    }
  };
  const pending = [];
  const env = {
    DB: db,
    RAW_BUCKET: { async put() {} },
    ATTACHMENT_QUEUE: { async send() {} },
    CALLBACK_SECRET: "test-secret",
    EXPECTED_APP_ID: "test-app",
    MEMORY_API_URL: "https://memory.example.test/",
    MEMORY_WRITE_TOKEN: "test-write"
  };
  const ctx = { waitUntil(promise) { pending.push(Promise.resolve(promise)); } };
  return { binds, forwarded, env, ctx, pending };
}

test("回调：D1 存精确 ID、旧 key，转发给记忆层的正文保留全部数字", async () => {
  const f = callbackEnvironment();
  const originalFetch = globalThis.fetch;
  globalThis.fetch = async (url, init) => {
    f.forwarded.push({ url: String(url), body: init.body });
    return new Response("{}", { status: 200 });
  };
  try {
    const text = v1Text("7317561334662515389", "wxid_a:\n<msg><appmsg><title>好</title><refermsg><type>3</type><svrid>1</svrid></refermsg><type>57</type></appmsg></msg>").replace("\"MsgType\":1", "\"MsgType\":49");
    const response = await worker.fetch(new Request("https://edge.example.test/callback/test-secret", { method: "POST", body: text }), f.env, f.ctx);
    await Promise.all(f.pending);
    assert.equal(response.status, 200);
    const message = f.binds.find((bind) => bind.sql.includes("INSERT INTO messages")).values;
    assert.equal(message[0], "v1:test-app:7317561334662516000");
    assert.equal(message[0], oldKey(text));
    assert.equal(message[6], "7317561334662515389");
    assert.equal(message[4], "QUOTE");
    assert.equal(message[8], 57);
    const raw = f.binds.find((bind) => bind.sql.includes("INSERT INTO raw_events")).values;
    assert.equal(raw[5], "7317561334662515389");
    assert.equal(raw[9], text);
    assert.equal(f.forwarded.length, 1);
    assert.equal(f.forwarded[0].url, "https://memory.example.test/write/raw-events");
    assert.ok(f.forwarded[0].body.includes(`"NewMsgId":7317561334662515389`));
    const sent = parseJsonLossless(f.forwarded[0].body);
    assert.equal(sent.lossless_ids, true);
    assert.equal(sent.received_at.length, 24);
    assert.equal(sent.body.Data.NewMsgId, "7317561334662515389");
  } finally {
    globalThis.fetch = originalFetch;
  }
});

test("导出：正文里的长整数写成精确数字字面量，并标 lossless_ids", async () => {
  const text = v1Text("7317561334662515389");
  const db = {
    prepare() {
      return {
        bind() { return this; },
        async all() {
          return { results: [{ id: 5, received_at: RECEIVED_AT, schema_version: "v1", appid: "test-app", account_wxid: "wxid_test", type_name: "TEXT", msg_id: "1032484822", new_msg_id: "7317561334662515000", msg_type: "TEXT", dedupe_key: "v1:test-app:7317561334662516000", event_json: text }] };
        }
      };
    }
  };
  const env = { ADMIN_API_KEY: "test-admin", DB: db };
  const response = await worker.fetch(new Request("https://edge.example.test/admin/export?limit=1", { headers: { authorization: "Bearer test-admin" } }), env, {});
  const bodyText = await response.text();
  assert.ok(bodyText.includes(`"NewMsgId": 7317561334662515389`));
  const exported = JSON.parse(bodyText).events[0];
  assert.equal(exported.new_msg_id, "7317561334662515389");
  assert.equal(exported.lossless_ids, true);
  assert.equal(exported.dedupe_key, "v1:test-app:7317561334662516000");
});

test("appmsg 自身类型只认直接子节点 <type>", () => {
  const iosQuote = "wxid_b:\n<?xml version=\"1.0\"?>\n<msg><appmsg appid=\"\" sdkver=\"0\"><title>好的</title><refermsg><type>49</type><svrid>1</svrid><content>&lt;msg&gt;&lt;appmsg&gt;&lt;type&gt;6&lt;/type&gt;&lt;/appmsg&gt;&lt;/msg&gt;</content></refermsg><patMsg><records><recordNum>0</recordNum></records></patMsg><type>57</type></appmsg></msg>";
  const androidQuote = "<msg><appmsg appid=\"\" sdkver=\"0\"><title>收到</title><type>57</type><refermsg><type>1</type><content>原文</content></refermsg></appmsg></msg>";
  const record = "<msg><appmsg><title>t</title><recorditem><![CDATA[<recordinfo><datalist><dataitem datatype=\"2\"><type>2</type></dataitem></datalist></recordinfo>]]></recorditem><type>19</type></appmsg></msg>";
  const miniapp = "<msg><appmsg appid=\"\"><title>示例</title><weappinfo><pagepath><![CDATA[pages/a?x=1&y=2]]></pagepath><type>2</type></weappinfo><type>33</type></appmsg></msg>";
  const tricky = "<msg><appmsg><!-- <type>1</type> --><type/><title a=\"x>y\" b='<type>3</type>'>t</title><type> <![CDATA[2001]]> </type></appmsg></msg>";
  assert.equal(appmsgOwnType(iosQuote), 57);
  assert.equal(appmsgOwnType(androidQuote), 57);
  assert.equal(appmsgOwnType(record), 19);
  assert.equal(appmsgOwnType(miniapp), 33);
  assert.equal(appmsgOwnType(tricky), 2001);
  assert.equal(appmsgOwnType("<msg><appmsg><title>t</title></appmsg><type>5</type></msg>"), null);
  assert.equal(appmsgOwnType("<msg><img aeskey=\"a\"/></msg>"), null);
  assert.equal(appmsgOwnType("<msg><appmsg><type>5"), null);
  const normalized = normalizeCallback(parseJsonLossless(v1Text("1", miniapp).replace("\"MsgType\":1", "\"MsgType\":49")), RECEIVED_AT);
  assert.equal(normalized.appmsgType, 33);
  assert.equal(normalized.typeName, "MINI_PROGRAM");
});
