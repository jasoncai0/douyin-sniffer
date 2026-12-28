# 多站点端到端实测验证报告

测试日期：2026-12-28
测试环境：macOS arm64 · `rustc 1.101.0` · `ffmpeg 7.1.1` · 本地 `douyin-sniffer`

## 1. 三平台实测汇总

| 平台 | 测试视频 | 传输协议与流形态 | 导出文件 | 封装后时长 | 文件体积 | 音视频编码与分辨率（`ffprobe` 核验） | 结论 |
| :--- | :--- | :--- | :--- | :--- | :--- | :--- | :--- |
| 抖音（`douyin.com`） | `AAA宇宙边角料`（`modal_id=7723612505989336370`） | DASH fMP4 双轨分离（`douyinvod.com`） | `data/exports/7723612505989336370-AAA宇宙边角料.mp4` | `2777.27s`（46分17秒，完整） | `158,674,827 B`（151.3 MB） | `hevc` 1280x720 + `aac` 44100Hz | 通过 |
| B站（`bilibili.com`） | `Rust很好，但是大部分公司用不上！`（`BV1ptt66WENJ`，原长 `02:29`） | DASH `.m4s` 双轨分离（`bilivideo.com` 多镜像节点） | `data/exports/bilibili-BV1ptt66WENJ.mp4` | `148.84s`（02分29秒，完整） | `2,765,167 B`（2.64 MB） | `av1` 640x360 + `aac` 44100Hz | 通过 |
| 腾讯视频（`v.qq.com`，非加密公开流） | `治愈！延时摄影记录花开的瞬间`（`x3300ciwy89`，原长 `02:25`） | 按序索引 MPEG-TS 分片流（`omexts.tc.qq.com` / `smtcdns.com`） | `data/exports/tencent-x3300ciwy89-concat.mp4` | `58.44s`（20s 窗口捕获 5 片 `index=0..4` 无损拼接） | `2,450,851 B`（2.34 MB） | `hevc` 864x486 + `aac` 48000Hz | 通过 |

## 2. 逐平台实测命令与输出

### 2.1 B站（Bilibili）

- 浏览器搜索入口：`https://search.bilibili.com/all?keyword=Rust%E8%AF%AD%E8%A8%80`
- 选定公开视频：`https://www.bilibili.com/video/BV1ptt66WENJ/`（无需登录、无验证码）
- 执行命令：

```bash
./target/debug/douyin-sniffer capture "https://www.bilibili.com/video/BV1ptt66WENJ/" \
  --timeout 30 --output ./data/exports/bilibili-BV1ptt66WENJ.mp4
```

- 实测耗时：约 6 秒（从拉起隔离 Chrome 到 `ffprobe` 识别 AV1 视频轨 + AAC 音频轨、`fetch` 拉全量、`ffmpeg -c copy` 导出完成）
- 程序 JSON 输出：

```json
{
  "site": "bilibili",
  "modal_id": "BV1ptt66WENJ",
  "search_keyword": null,
  "video_stream_id": "11133fef757febaa8a6a4953",
  "audio_stream_id": "0f0d25b855478d313a20e2af",
  "output_mp4": "./data/exports/bilibili-BV1ptt66WENJ.mp4",
  "probe": {
    "format_name": "mov,mp4,m4a,3gp,3g2,mj2",
    "duration_secs": 148.839909,
    "size_bytes": 2765167,
    "codecs": ["av1", "aac"]
  }
}
```

- `ffprobe` 核验：

```text
stream|codec_name=av1|codec_type=video|width=640|height=360
stream|codec_name=aac|codec_type=audio|sample_rate=44100
format|duration=148.839909|size=2765167
```

### 2.2 腾讯视频（Tencent Video，非加密公开流）

- 浏览器搜索入口：`https://v.qq.com/` 搜索 `延时摄影`
- 选定公开视频：`https://v.qq.com/x/page/x3300ciwy89.html`（非 VIP、非 DRM、无验证码）
- 执行命令：

```bash
./target/debug/douyin-sniffer capture "https://v.qq.com/x/page/x3300ciwy89.html" \
  --timeout 20 --output ./data/exports/tencent-x3300ciwy89-concat.mp4
```

- 实测发现与当场修复：
  1. 腾讯视频播放器不单独发起 `.m3u8` HTTP 请求，而是由 JSON 清单直接驱动按序拉取 `00_*.ts?index=0`、`01_*.ts?index=1`、...、`04_*.ts?index=4` 分片；同时会出现 `302` 重定向响应。
  2. 已在 `src/proxy.rs` 过滤非 `2xx` 响应并增加 `lock_context` 防止第三方埋点参数（如 `?id=28`）覆盖目标 `modal_id`。
  3. 已在 `src/remux.rs` 与 `src/workflow.rs` 新增 `remux_ts_segments_to_mp4`：自动按 `index` 去重排序并用 `ffmpeg -f concat -c copy -bsf:a aac_adtstoasc -movflags +faststart` 无损拼合为标准 MP4。
- 程序 JSON 输出：

```json
{
  "site": "tencent_video",
  "modal_id": "x3300ciwy89",
  "search_keyword": null,
  "video_stream_id": "9364b1749160e842f6d60d7b",
  "audio_stream_id": null,
  "output_mp4": "./data/exports/tencent-x3300ciwy89-concat.mp4",
  "probe": {
    "format_name": "mov,mp4,m4a,3gp,3g2,mj2",
    "duration_secs": 58.4397,
    "size_bytes": 2450851,
    "codecs": ["hevc", "aac"]
  }
}
```

- `ffprobe` 核验：

```text
stream|codec_name=hevc|codec_type=video|width=864|height=486
stream|codec_name=aac|codec_type=audio|sample_rate=48000
format|duration=58.439700|size=2450851
```

### 2.3 抖音（Douyin）

- 测试链接：`https://www.douyin.com/search/AAA%E5%AE%87%E5%AE%99%E8%BE%B9%E8%A7%92%E6%96%99?aid=649a2b98-97cb-496c-82dc-a55f94f80a81&modal_id=7723612505989336370&type=general`
- 实测结果：捕获 130.5 MB HEVC 视频轨 + 19.8 MB AAC 音频轨，24 秒内流式拉完并无损导出 151.3 MB 完整 46 分 17 秒 MP4。
- `ffprobe` 核验：

```text
stream|codec_name=hevc|codec_type=video|width=1280|height=720
stream|codec_name=aac|codec_type=audio|sample_rate=44100
format|duration=2777.272993|size=158674827
```

## 3. 自动化回归测试

- `cargo test`：10 项单元测试 + 1 项端到端代理抓包/分片重组/FTS5 检索/FFmpeg 导出测试，全部通过（11/11）。
- 未登录状态下 B站默认下发 360P/480P 公开流；腾讯视频按播放器缓冲节奏分段拉取 `.ts`，若需采集整片时长可增大 `--timeout`（如 `--timeout 120`）。受 DRM 保护或含 `#EXT-X-KEY` 加密的付费内容会被程序主动拒绝。
