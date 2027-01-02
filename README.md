# douyin-sniffer

基于 Rust 的多站点本地 HTTPS 代理视频抓包、分片重组、FFmpeg 无损封装 MP4 与 SQLite FTS5 全文检索工具。
支持抖音、B站、腾讯视频、小红书、快手、火山、爱奇艺、优酷、YouTube（仅非加密/非 DRM 公开流）及通用 MP4 / DASH / HLS 站点；输入视频或搜索页链接，一条 `capture` 命令即可自动拉起隔离 Chrome 走本地代理抓流、识别 DASH 双轨 / 明文 HLS / 索引 TS 分片并无损导出标准 MP4。

```bash
# 抖音
cargo run -- capture "https://www.douyin.com/search/AAA%E5%AE%87%E5%AE%99%E8%BE%B9%E8%A7%92%E6%96%99?aid=649a2b98-97cb-496c-82dc-a55f94f80a81&modal_id=7723612505989336370&type=general"

# B站（自动识别 BV 号、.m4s DASH 音视频双轨与 Referer）
cargo run -- capture "https://www.bilibili.com/video/BV1ptt66WENJ/"

# 腾讯视频（非 DRM 公开流，自动按序无损拼接 .ts 分片；长视频可调大 --timeout）
cargo run -- capture "https://v.qq.com/x/page/x3300ciwy89.html" --timeout 60
```

## 多站点支持矩阵

| 站点 | URL 解析与身份提取 | 流形态与 CDN 处理 | 限制与合规边界 |
| :--- | :--- | :--- | :--- |
| 抖音（`douyin.com`） | 解析 `modal_id` / `aweme_id` / 搜索词与 `/video/<id>` | DASH fMP4 双轨（HEVC/H.264 + AAC），`/video/tos/` 剥离边缘节点归一化 | 不绕过登录/人机验证 |
| B站（`bilibili.com`） | 解析 `BV` / `av` / `ep` 与 `search.bilibili.com` 关键词 | DASH `.m4s` 双轨，`/upgcxcode/` 兼容多镜像与第三方 MCDN 节点并补齐 `Referer` | 未登录默认 360P/480P；不绕过 DRM |
| 腾讯视频（`v.qq.com`） | 解析 `vid`（`/x/page/<vid>.html`、`/x/cover/.../<vid>.html`）与搜索词 | 明文 HLS `.m3u8` 或索引 MPEG-TS 分片按 `index` 自动无损拼接 | **明确拒绝** `#EXT-X-KEY` 加密 HLS 与 Widevine/FairPlay DRM / VIP 付费墙 |
| 小红书（`xiaohongshu.com`） | 解析 `/explore/<note_id>`、`/discovery/item/<id>` 与搜索词 | `xhscdn.com` MP4/HLS，剥离边缘节点差异并携带 `Referer` | 需登录的笔记请切 `proxy` 手动模式 |
| 快手（`kuaishou.com`） | 解析 `/short-video/<photo_id>`、`/f/<id>` 与 `searchKey` | `kwimgs.com` / `yximgs.com` / `kwaicdn.com` MP4/HLS 边缘节点归一化 | 不绕过风控/验证码 |
| 火山（`huoshan.com`） | 解析 `/item/<id>`、`/hotsoon/s/<id>`、`item_id` | 复用字节 `/video/tos/` TOS VOD 归一化与分片重组 | 仅非加密公开流 |
| 爱奇艺（`iqiyi.com`） | 解析 `/v_<tvid>.html`、`/w_<tvid>.html` 与 `so.iqiyi.com/so/q_<kw>` | 支持明文 `.m3u8` / `.ts` / `.mp4`，自动携带 `Referer` | **明确拒绝**加密 HLS 与 DRM/VIP 内容 |
| 优酷（`youku.com`） | 解析 `/v_show/id_<vid>.html` 与 `so.youku.com/search_video/q_<kw>` | 支持明文 `.m3u8` / `.ts` / `.mp4`，自动携带 `Referer` | **明确拒绝**加密 HLS 与 DRM/VIP 内容 |
| YouTube（`youtube.com` / `youtu.be`） | 解析 `watch?v=`、`/shorts/<id>`、`youtu.be/<id>` 与 `search_query` | `googlevideo.com/videoplayback` 按 `(id, itag)` 归一化并解析 `?range=` + `clen` | 仅支持非 DRM 公开流；遇到 `encv`/`enca` 自动跳过 |
| 通用站点 | 保留原 URL 与 `origin` 作为 `Referer` | 自动识别单轨 MP4/FLV、DASH 双轨、明文 HLS `.m3u8` 与索引 `.ts` | 遇到 `encv`/`enca` 或 `#EXT-X-KEY` 加密流自动中止并报错 |

## 环境依赖

- Rust 1.80+（`cargo` / `rustc`）
- `ffmpeg` 与 `ffprobe`（已加入 `PATH`，用于轨道探测与 `-c copy` 无损合流）
- 本机已安装 Google Chrome 或 Chromium（macOS / Linux 自动探测，也支持 `--chrome-bin` 指定）

## 架构与自动化工作流

```mermaid
flowchart LR
    A[输入抖音链接] --> B[parse-url 解析<br/>modal_id / 搜索词 / 规范视频页]
    B --> C[启动本地 HTTPS MITM 代理<br/>hudsucker + rcgen CA]
    C --> D[隔离 Chrome 挂载代理打开视频页]
    D --> E[sniffer 嗅探媒体流<br/>处理 206 Content-Range 与 CDN 节点切换]
    E --> F[ffprobe 自动分类<br/>过滤测试片 / 识别 DASH 视频轨+音频轨]
    F --> G[fetch 流式补全剩余字节并入库 SQLite FTS5]
    G --> H[ffmpeg -c copy -movflags +faststart<br/>无损合流导出标准 MP4]
```

核心模块说明：

- `src/url_parser.rs`：解析抖音搜索页与视频页 URL，提取 `search_keyword`、`modal_id`（`aweme_id`）和规范视频链接 `https://www.douyin.com/video/<id>`。
- `src/proxy.rs`：使用 `hudsucker` + `rcgen` 启动本地 HTTPS 代理，自动关联当前会话的 `modal_id` 与搜索词。
- `src/sniffer.rs`：按 `Content-Type` 与媒体路径过滤响应，解析 `Content-Range` 按精确字节偏移直写磁盘，并对 `/video/tos/` 路径做 CDN 节点无关哈希，防止边缘节点切换导致同流拆裂。
- `src/storage.rs`：SQLite + FTS5 存储与多条件检索，自动合并乱序、重叠的 `206 Partial Content` 字节区间并计算完整性。
- `src/remux.rs`：封装 `ffmpeg`（`-c copy -movflags +faststart`）与 `ffprobe`，支持单流直出与 DASH 音视频双轨无损合流。
- `src/workflow.rs`：固化端到端自动化 `capture` 流程（建代理 -> 启 Chrome -> 探测轨道 -> 补全分片 -> 无损导出 -> 清理临时进程）。

## 完整工作流演示（实测样例）

以搜索链接 `AAA宇宙边角料`（`modal_id=7723612505989336370`）为例：

### 方式一：全自动一条命令（推荐）

```bash
cargo build --release
./target/release/douyin-sniffer capture \
  "https://www.douyin.com/search/AAA%E5%AE%87%E5%AE%99%E8%BE%B9%E8%A7%92%E6%96%99?aid=649a2b98-97cb-496c-82dc-a55f94f80a81&modal_id=7723612505989336370&type=general"
```

执行后程序会自动完成以下步骤并输出 JSON 结果：

1. 解析出 `search_keyword = "AAA宇宙边角料"`、`modal_id = "7723612505989336370"`、规范页 `https://www.douyin.com/video/7723612505989336370`。
2. 在本机随机空闲端口启动 HTTPS 代理并拉起临时隔离目录的 Chrome 访问该视频页。
3. 自动跳过抖音启动探测片（如 `uuu_265.mp4`）与特效素材，用 `ffprobe` 识别出真正的 DASH 视频轨（HEVC 1280x720，130.5 MB）与音频轨（AAC 44100Hz 双声道，19.8 MB）。
4. 关闭临时 Chrome 与代理，通过 `fetch` 流式拉取完整双轨字节并写入 `data/raw/`。
5. 调用 `ffmpeg -c copy -movflags +faststart` 无损合并导出至 `data/exports/7723612505989336370-AAA宇宙边角料.mp4`（约 151.3 MB，时长 46 分 17 秒）。

示例输出：

```json
{
  "modal_id": "7723612505989336370",
  "search_keyword": "AAA宇宙边角料",
  "video_stream_id": "9a37ddd7adb3c103731fc155",
  "audio_stream_id": "dcbf73e8cc787baea1062562",
  "output_mp4": "./data/exports/7723612505989336370-AAA宇宙边角料.mp4",
  "probe": {
    "format_name": "mov,mp4,m4a,3gp,3g2,mj2",
    "duration_secs": 2777.272993,
    "size_bytes": 158674827,
    "codecs": ["hevc", "aac"]
  }
}
```

### 方式二：分步手动模式（适用于需要登录或手动过验证的页面）

1. 生成本地 CA 证书（可选，若使用系统浏览器而非隔离 Chrome）：
```bash
douyin-sniffer init-ca
```

2. 启动本地代理并绑定目标上下文：
```bash
douyin-sniffer proxy --addr 127.0.0.1:8888 \
  --target-url "https://www.douyin.com/video/7723612505989336370"
```

3. 在挂载了 `http://127.0.0.1:8888` 代理的浏览器中打开页面并播放视频。

4. 搜索已抓到的媒体流、补全未缓冲完的字节并导出：
```bash
# 全文与结构化检索（支持关键词、modal_id、作者、类型、最小体积、完整度过滤）
douyin-sniffer search --query "宇宙边角料" --min-size 500000

# 对长视频直接流式补全剩余字节
douyin-sniffer fetch <video_stream_id> <audio_stream_id>

# 双轨无损合成 MP4（单轨流可省略 --audio-stream-id）
douyin-sniffer export <video_stream_id> --audio-stream-id <audio_stream_id>
```

## 三平台端到端实测验证与引导

完整实测日志与 `ffprobe` 核验输出见：[docs/e2e-verification-report.md](docs/e2e-verification-report.md)。

| 平台 | 实测样本 | 捕获形态 | 导出结果（`ffprobe` 核验） | 建议参数与注意事项 |
| :--- | :--- | :--- | :--- | :--- |
| 抖音 | `AAA宇宙边角料`（`7723612505989336370`） | DASH fMP4 双轨 | `2777.27s`（46分17秒）· `151.3 MB` · `hevc` 1280x720 + `aac` | 默认参数即可；自动过滤 `uuu_265.mp4` 探测片并 `fetch` 拉全量 |
| B站 | `Rust很好，但是大部分公司用不上！`（`BV1ptt66WENJ`） | DASH `.m4s` 双轨 | `148.84s`（02分29秒完整，耗时 6s）· `2.64 MB` · `av1` 640x360 + `aac` | 未登录默认下发 360P/480P；如需 1080P+ 请用 `proxy` 手动模式配合已登录浏览器 |
| 腾讯视频（非加密公开流） | `治愈！延时摄影记录花开的瞬间`（`x3300ciwy89`） | 索引 `.ts` 分片拼接 | `58.44s`（20s 窗口拼合 5 片 `index=0..4`）· `2.34 MB` · `hevc` 864x486 + `aac` | 播放器按播放进度分段拉取 `.ts`，如需采满整片请调大 `--timeout`（如 `--timeout 120`）；加密/DRM 流会被主动拒绝 |

### 常见问题与排查引导

1. **页面弹出登录或滑块验证导致 `capture` 超时**：改用「方式二：分步手动模式」，先跑 `douyin-sniffer proxy --addr 127.0.0.1:8888 --target-url "<URL>"`，在挂载代理的浏览器中手动完成登录后播放，再执行 `search` / `fetch` / `export`。
2. **腾讯视频只导出前几十秒**：腾讯视频非加密公开流不单独请求 `.m3u8`，而是按播放器缓冲节奏逐片拉取 `index=0, 1, 2...` 的 `.ts` 分片；增大 `capture` 的 `--timeout`（略高于视频缓冲耗时）即可采集更多或全部分片并自动无损拼接。
3. **提示 `refusing encrypted/DRM HLS playlist` 或抓不到清晰流**：目标视频启用了 `#EXT-X-KEY` 加密或 Widevine/FairPlay DRM，本工具按合规边界主动拒绝解密。

## CLI 命令一览

| 命令 | 说明 |
| :--- | :--- |
| `capture <url>` | 端到端全自动抓包、识别轨道、补全并导出 MP4 |
| `parse-url <url>` | 解析抖音搜索/视频链接，输出关键词、ID 与规范链接 |
| `init-ca` | 生成本地根 CA 证书与私钥（存放于 `data/ca/`） |
| `proxy` | 启动本地 HTTPS MITM 抓包代理 |
| `list` | 列出最近捕获的媒体流与完整度 |
| `search` | 基于 SQLite FTS5 进行全文与多条件组合检索 |
| `tag <stream_id>` | 手动补充标题、作者、标签等元数据以增强检索 |
| `fetch <stream_id...>` | 对已抓到的分片流流式拉取完整字节 |
| `export` | 调用 `ffmpeg -c copy` 无损导出标准 MP4（支持 `--upload-quark` 自动转存夸克网盘） |
| `upload-quark <files...>` | 将本地导出的 MP4 等文件通过官方 `quarkclouddrive` CLI 转储到夸克网盘 |

## 夸克网盘转储集成

本机安装并登录 `quarkclouddrive` 官方 CLI 后，支持以下三种转储方式（自动探测 `quark-drive.cjs`，也可用 `--quark-cli` 或环境变量 `QUARK_DRIVE_CLI` 指定路径）：

```bash
# 1. 抓包导出后自动转储到夸克网盘指定目录
douyin-sniffer capture "<视频URL>" --upload-quark --quark-parent-fid <目标目录FID>

# 2. 对已抓到的流导出 MP4 并同步上传
douyin-sniffer export <stream_id> --upload-quark --quark-parent-fid <目标目录FID>

# 3. 直接上传任意本地已导出的视频文件
douyin-sniffer upload-quark ./data/exports/douyin-7717582258579737896.mp4 --parent-fid <目标目录FID>
```

## 运行测试

```bash
cargo test
```

包含 10 项单元测试（多站点 URL 解析、`Content-Range` 解析、媒体类型识别、B站 CDN 镜像归一化、`#EXT-X-KEY` 加密检测、乱序/重叠区间合并与 FTS5 检索）以及 1 项端到端集成测试（本地生成真实 H.264 + AAC 视频 -> 模拟 206 乱序重叠分片服务 -> 经本地代理抓包重组 -> 搜索命中 -> FFmpeg 无损导出并用 `ffprobe` 校验）。

## 合规说明

本项目仅用于个人网络协议学习、媒体流调试及对已获授权内容的本地归档。项目不包含任何绕过 DRM 加密、破解私有风控签名或自动绕过登录/人机验证的功能；使用者应自行遵守目标平台服务条款及著作权相关法律法规。
