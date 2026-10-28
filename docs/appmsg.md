# appmsg 类型图鉴

微信消息 `MsgType=49` 的内容是一段 `<msg><appmsg>…</appmsg></msg>`，具体是什么由 appmsg 自己的 `<type>` 决定。本页按记忆层里实际收到过的类型整理：关键节点、能不能发、怎么发。示例全部是编造的占位数据。

“接口受理”指 GeWe 返回 `ret=200` 和 newMsgId；主号经接口发出的消息不回到记忆层，显示效果只能在手机上看，单列为“待目测”。实测日期都是 2026-10-28。

## 读取时的两个坑（2026-10-28 已根治）

- **自己的 `<type>` 不一定是第一个 `<type>`。** iOS 发的引用把 `<refermsg>`（里面有被引消息的 `<type>`）写在自己的 `<type>57</type>` 前面，小程序把 `<weappinfo><type>2</type>` 写在 `<type>33</type>` 前面，聊天记录的 CDATA 里还藏着整条消息。以前 edge 和记忆层取第一个 `<type>`，约一千条引用被归成 `AppMsg`，约一百条小程序显示为 `AppMsg` 类型 2。现在 edge（`appmsgOwnType`）、记忆层入库与 CLI（`gewe_skill_core::appmsg::appmsg_own_type`）用同一种标签深度扫描：只认第一个 `<appmsg>` 的直接子节点 `<type>`，跳过注释、CDATA、处理指令和自闭合标签。历史数据用 `gewe-skill maintenance reclassify-appmsg --dry-run/--apply` 重算 `kind` 与 `appmsg_type`。
- **newMsgId 曾被取整。** edge 以前用 `JSON.parse` 解析回调，19 位的 NewMsgId 被取整到双精度（例如 `…725409` 变成 `…725400`）。现在 edge 先把字符串外 16 位及以上的整数字面量改成字符串再解析，转发给记忆层与导出时原样写回数字，记忆层的 `new_msg_id` 是精确值，`new_msg_id_exact=true`。
- **message_key 是不透明的历史标识。** 它仍按旧算法生成：`v1:<appid>:<String(Number(NewMsgId))>`，也就是取整后的形式，这样附件、语音转写、身份等按 message_key 关联的数据不断链、不重复。不要从 message_key 解析 newMsgId，读 `new_msg_id` 并看 `new_msg_id_exact`。
- 旧消息用 `gewe-skill maintenance backfill-exact-msg-ids --dry-run/--apply` 从 edge 保存的回调原文（30 天）补精确值；更早的取不回，`new_msg_id_exact=false`，发送侧再问 edge 一次，仍取不到就用取整值，回执里 `svrid_exact=false`。

## 总表

| type | 名称 | 关键节点 | 能否发、怎么发 | 实测 |
| --- | --- | --- | --- | --- |
| 1 | 应用分享的文字 | `title`、`appattach` | postAppMsg 手写可发；`forward` 原样转发 | 受理，待目测 |
| 3 | 音乐（旧式，网易云等） | `title`、`des`（歌手）、`url`、`dataurl`（音频）、`thumburl`、`songalbumurl`，appmsg `appid` 决定来源标 | `send music` 构造，`--app qq\|netease` 写来源 appid | 播放正常；来源标待目测 |
| 4 | App 视频分享（B 站、抖音等） | `title`、`des`、`url`、`appattach` 缩略图 | `forward` 原样转发 | 未实发 |
| 5 | 链接、公众号文章 | `title`、`des`、`url`、`thumburl`、`mmreader` | `send link`（postLink，GeWe 把缩略图传上 CDN）；`forward`（forwardUrl）；也可 postAppMsg 手写，缩略图走 `thumburl` 直链 | link 与 forward 已通过；手写待目测 |
| 6 | 文件 | `appattach`：`totallen`、`cdnattachurl`、`aeskey`、`fileext`；`md5` | `send file`；`forward`（forwardFile） | 已通过 |
| 7 | 小程序、游戏的通知卡 | `weappinfo`、`directshare` | 不发 | |
| 8 | 第三方动图 | `appattach`、`emoticonmd5` | 未验证，不发 | |
| 15 | 表情包分享 | `emoticonshared` | 不发 | |
| 17 | 发起实时位置共享 | `title` | 不能发，需要实时会话 | |
| 19 | 聊天记录 | `des`（预览）、`recorditem`（CDATA 包着 `recordinfo`） | `send record` 构造；`forward` 原样转发 | 受理，待目测 |
| 24 | 笔记 | `recorditem` 里是 htm 文件项 | `forward` 原样转发 | 未实发 |
| 33 | 小程序 | `weappinfo`：`appid`、`username`、`pagepath`、`weappiconurl`；`sourcedisplayname`；`appattach` CDN 封面 | `send miniapp`（postMiniApp，封面经 downloadCdn 取回原图）；`forward`（forwardMiniApp） | 原节点重发封面空白；CDN 封面待目测 |
| 36 | App 分享来的小程序 | 同 33，另有 appmsg `appid`、`url` | 同 33 | 同 33 |
| 40 | 太大的聊天记录占位 | `realinnertype=19`、`xmlfulllen`，没有 `recorditem` | 不能转发，内容不在消息里 | |
| 41 | 微信提醒 | `mmschedule` | 不发 | |
| 44 | 视频号活动卡 | `weappinfo` | 未验证，不发 | |
| 50 | 视频号名片 | `findernamecard` | 未验证，不发 | |
| 51 | 视频号视频 | `finderFeed` | `send finder`、`forward`，都走 postAppMsg | 受理，待目测 |
| 53 | 接龙 | `title`、`extinfo/solitaire_info` | `send jielong` 新建或加一条 | 受理，待目测 |
| 57 | 引用回复 | `title`（回复文字）、`refermsg` | `send quote`；`forward` 按微信习惯只转回复文字 | 受理，待目测 |
| 63 | 视频号直播 | `finderLive` | `forward` 原样转发 | 未实发 |
| 68、101 | 轻应用、小游戏活动 | `liteapp` | 不发 | |
| 74 | 文件上传通知 | 只有文件名和大小，没有 CDN 地址 | 不能发，等随后的 6 | |
| 76 | 音乐（新式，QQ 音乐等） | `musicShareItem`、`songlyric`、appmsg `appid` | `forward` 原样转发；手写可参照 3 | 受理，待目测 |
| 82、130 | 新版本才显示的内容 | | 不发 | |
| 87 | 群公告 | `announcement`、`textannouncement` | 不发，群公告走群管理接口 | |
| 92 | 听一听音频 | `tingListenItem` | `forward` 原样转发 | 未实发 |
| 109 | 游戏战报 | `wxgamecard` | 不发 | |
| 124 | 微信礼物 | `ecsgift` | 涉及资金，不构造不发 | |
| 131 | 局域网传来的文件 | `laninfo` | 不发 | |
| 2000 | 转账 | `wcpayinfo` | 涉及资金，不构造不发 | |
| 2001 | 红包 | `wcpayinfo` | 涉及资金，不构造不发 | |

非 appmsg 的两类也在这里：名片（MsgType 42，`<msg username nickname …>`）用 `send card`，`forward` 用卡片里的 `username`（可能是 v3_ 或 gh_）调 postNameCard，已受理；定位（MsgType 48）见下文。

`forward` 只放行表里写了 forward 的类型，转账、红包、礼物和没验证过的类型直接报错；确需发其他节点时用 `send appmsg` 原样发送。

## 引用（57）

```xml
<appmsg appid="" sdkver="0">
  <title>收到，下午处理</title>
  <type>57</type>
  <refermsg>
    <type>1</type>
    <svrid>1234567890123456789</svrid>
    <fromusr>10000000001@chatroom</fromusr>
    <chatusr>wxid_test_a</chatusr>
    <displayname>测试甲</displayname>
    <content>明天上午开会</content>
    <msgsource>&lt;msgsource&gt;…&lt;/msgsource&gt;</msgsource>
    <createtime>1790000000</createtime>
  </refermsg>
</appmsg>
```

- `type`：被引消息的原始类型，1 文字、3 图片、34 语音、42 名片、43 视频、47 表情、48 位置、49 appmsg（文件、链接、小程序、聊天记录、引用本身都是 49）。
- `svrid`：被引消息的 NewMsgId，点引用块跳回原消息靠它，要精确值。
- `fromusr`：群里是群 ID；私聊是被引消息的发送者（引用自己时就是自己）。`chatusr`：被引消息的发送者，私聊里客户端有时省略，构造时总写上。
- `displayname`：引用块上显示的名字，所有人可见。取群名片，其次微信昵称，记忆层没有时调 GeWe getBriefInfo；不用你的备注。
- `content`：文字消息放原文；其他类型放原消息完整 XML，按普通文本转义（`&lt;msg&gt;…`）。群里收到的常带 `wxid:\n` 前缀，构造时不加。图片、文件、链接靠这段 XML 显示缩略图和标题。
- `msgsource`、`createtime`：客户端都会带，记忆层有就带上。只带 type、svrid、fromusr、chatusr、displayname、content 的最小形式也被受理，显示是否一致待目测。
- 只能在同一会话里引用；CLI 发现被引消息不在收件会话时报错。

## 聊天记录（19）

外层 `des` 是气泡上的预览（`名字: 摘要` 每行一条），`recorditem` 用 CDATA 包着 `recordinfo`：

```xml
<recordinfo>
  <title>群聊的聊天记录</title>
  <desc>测试甲: 明天上午开会&#x0A;测试乙: [图片]</desc>
  <datalist count="2">
    <dataitem datatype="1" dataid="<32 位十六进制>">
      <datadesc>明天上午开会</datadesc>
      <sourcename>测试甲</sourcename>
      <sourceheadurl>https://example.test/head.jpg</sourceheadurl>
      <sourcetime>2026-09-21 21:33:20</sourcetime>
      <srcMsgCreateTime>1790000000</srcMsgCreateTime>
      <fromnewmsgid>1234567890123456789</fromnewmsgid>
    </dataitem>
    <dataitem datatype="2" dataid="…">
      <datafmt>jpg</datafmt><cdnthumburl>…</cdnthumburl><cdnthumbkey>…</cdnthumbkey>
      <cdndataurl>…</cdndataurl><cdndatakey>…</cdndatakey><datasize>…</datasize><fullmd5>…</fullmd5>
      …
    </dataitem>
  </datalist>
  <isChatRoom>1</isChatRoom>
</recordinfo>
```

- datatype：1 文字、2 图片、4 视频、5 链接、8 文件、17 嵌套聊天记录、19 小程序、22 视频号、37 表情。`send record` 构造 1、2、4、5、8；其余类型写成一行文字，例如 `[语音]`、`[位置] 示例大厦`、`[小程序] 示例`。引用回复写成它的回复文字。
- 图片项按真实客户端直接引用原消息 CDN 时的写法（2026-10-28 对照服务器上约两千个图片项）：有原图（`cdnbigimgurl` 且 `hdlength` 非 0）时 `cdndataurl` 指原图、`datasize`=`hdlength`、`ishighqualityresources`=1，否则指 `cdnmidimgurl`、`datasize`=`length`；`fullmd5`=`md5`（md5 是原图的）、`cdndatakey`=`aeskey`、`cdnthumburl`/`cdnthumbkey`/`thumbsize`/`thumbwidth`/`thumbheight` 取缩略图属性，`filetype`=1，`datafmt`=jpg；另写 `<group>`，按 CDN 文件类型列出原图（`fileid`、`key`、`filetype` 1、`filesize`、`filemd5`）、中图（`midfiletype` 2，仅在有原图时）与缩略图（`thumbfiletype` 3）。客户端自己建记录时多半把图片复制成新的 CDN 文件（`cdndataurl` 与原消息不同），还带 `thumbfullmd5`、`messageuuid`、`hashusername`，这些我们算不出，不写。上一版把 `datasize` 写成中图大小却配原图 md5，手机打不开、电脑能开（电脑按 md5 命中本地缓存），新写法待手机目测。文件项另带文件 appmsg 的 `appid`。视频取 `<videomsg>` 的 `cdnvideourl`、`aeskey`、`playlength`；文件取 `appattach` 的 `cdnattachurl`、`aeskey`、`totallen`、`fileext`；链接写 `datatitle`、`datadesc`、`link` 和 `weburlitem`。图片和文件能否在记录里点开，取决于原 CDN 文件是否还在，待目测。
- recordinfo 里的文字先按 XML 转义，换行写成 `&#x0A;`（客户端也这样），整段再包 CDATA，内容里出现 `]]>` 时拆成两段。
- 默认标题：都来自群聊时 `群聊的聊天记录`，来自一个私聊时 `甲与乙的聊天记录`，混合来源 `聊天记录`；`--title` 可改。每份最多 100 条。

## 小程序（33、36）

两条路：

- **postMiniApp**：`miniAppId`（weappinfo/appid）、`userName`（weappinfo/username，形如 `gh_xxx@app`）、`title`、`pagePath`（weappinfo/pagepath）、`displayName`（sourcedisplayname）、`coverImgUrl`。GeWe 会下载封面重新上传，所以封面必须是可公网访问的 URL；收到的卡片大多只有 CDN 封面（`appattach/cdnthumburl`、`cdnthumbaeskey`、`cdnthumblength`），没有 http 链接。
- **CDN 封面**：`send miniapp --from-message K` 与小程序 `forward` 用 GeWe `message/downloadCdn`（`type` 3，`suffix` jpg，`totalSize`=cdnthumblength）取回原封面，暂存到 edge 外发目录后交给 postMiniApp/forwardMiniApp，回执 `cover_source=cdn`。顺序是 `--cover`、XML 里的 http 封面、CDN 封面、小程序图标（`weappiconurl`，`cover_source=icon`）。downloadCdn 是只读调用，`--dry-run` 也会执行，算 GeWe 当天下载次数。
- **postAppMsg 原节点**：把收到的 `<appmsg>` 原样发出。2026-10-28 王在手机上看到封面空白，不再作为默认，只在取不到任何封面（回执 `cover_source=original_node`、`cover_cdn_error` 写原因）或卡片没有 appid 时使用。
- 有的卡片 weappinfo/appid 为空，只能走原节点。

## 音乐（3、76）

type 3 的必要节点是 `title`、`des`（歌手）、`url`（点卡片打开的页面）、`dataurl`（气泡里播放的音频）、`thumburl` 或 `songalbumurl`（封面，客户端直接加载）。`lowurl`、`lowdataurl` 与前两者相同。type 76 是 QQ 音乐等新式卡片，带 `musicShareItem`、`songlyric` 和来源 appid，收到的可原样转发。

卡片下方的来源标来自 `<appmsg appid="…">`：只转发 appmsg 节点的 type 76 也显示“QQ 音乐”。`<appinfo>`（`version`、`appname`）是 `<msg>` 下与 appmsg 同级的节点，postAppMsg 只收 appmsg 节点，带不上。`send music --app` 用收到的卡片里核实过的 appid：`qq` 为 `wx5aa333606550dfd5`（QQ音乐），`netease` 为 `wx8dd6ecd81906fd84`（网易云音乐）；酷狗、酷我在记忆层里没有见过，`--app kugou|kuwo` 要求同时给 `--appid`。`--appid` 覆盖 `--app`，`--appname` 只进回执。

## 视频号（51）

收到的 `finderFeed` 有 `objectId`、`objectNonceId`、`username`（`v2_…@finder`）、`nickname`、`avatar`、`desc`、`mediaList/media`（`url`、`thumbUrl`、`coverUrl`、`width`、`height`、`videoPlayDuration`、`mediaType`）。

- sendFinderMsg 的字段与它一一对应：`id`=objectId，`nonceId`=objectNonceId，`thumbUrl` 去掉末尾的 `&token=…`，`thumbUrlToken` 填 `&token=…`，`videoPlayLen`=videoPlayDuration。实测受理但不返回 newMsgId（不能撤回），而且 objectId 可能超过有符号 64 位。
- 所以 `send finder` 与 `forward` 都把 `finderFeed` 放进一个 type 51 节点用 postAppMsg 发出，有 newMsgId。`send finder` 也认引用里转义着的视频号。

## 定位（48）

postLocation 的 `content` 是整段 `<msg><location …/></msg>`：`x` 纬度、`y` 经度、`scale`、`label`（地址）、`poiname`（地名）、`poiid`、`maptype`。属性值要转义引号与 `&`。受理时 msgId 返回 0。`send location` 从坐标或已存位置构造，`forward` 重建同一段 XML，去掉原消息里的 `fromusername`。

## 接龙（53）

```xml
<appmsg appid="" sdkver="0">
  <title>#接龙
周五聚餐

1. 测试甲 2 位</title>
  <type>53</type>
  <extinfo><solitaire_info><![CDATA[<solitaire><tt>0-8</tt><s>.</s><au>wxid_test_a</au><hrt>1</hrt><loss>0</loss><sid>1790000000000_1234</sid><content><s>1</s><i><u>wxid_test_a</u><h>0</h><s>.</s><t>1790000000</t><r>13-7</r></i></content></solitaire>]]></solitaire_info></extinfo>
</appmsg>
```

- 正文全在 `title`，`solitaire_info` 用“起点-长度”标出各段：`tt` 标题段，`ex` 示例段，`tl` 末尾说明段，每个 `<i>` 一条，`u` 是参与者、`t` 是时间、`r` 是这一条的范围。范围按 UTF-16 码元计，表情占两个。
- 加入接龙就是发一张更新后的卡片：保留 `sid`、`au` 等字段，在最后一条后面插入 `\nN. 内容`，末尾说明段的起点随之后移。`send jielong --from-message K` 这样做，起新接龙用 `--topic`，标题前没有 `#接龙` 时自动补上。只能发到群里。

## 应用文字（1）与链接（5）

- type 1 只有 `title`，常见于第三方 App 分享的一句话；手写 `<appmsg><title>…</title><type>1</type></appmsg>` 被受理，显示成文字气泡还是卡片待目测。
- type 5 走 postLink 时 GeWe 会把 `thumbUrl` 下载后传上 CDN（限 50 KB）；手写 type 5 的 appmsg 时缩略图只能写 `thumburl` 直链，由客户端加载，可以带 `showtype`、`mmreader` 等 postLink 不支持的节点。收到的链接原样转发用 forwardUrl。

## 转义规则

- 元素文字转义 `&`、`<`、`>`；属性值另转义 `"`，换行写 `&#x0A;`。
- 嵌套 XML（引用的 `content`、`msgsource`）当普通文字转义；`recorditem`、`solitaire_info` 整段包 CDATA。
- XML 不允许的控制字符直接丢弃。
- 读取时 CDATA 原样取出，其余文字解码五个预定义实体和数字字符引用。
