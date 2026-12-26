# LX 自定义源宿主

Linux 端在子进程中用 QuickJS-NG（`rquickjs`）执行 LX 自定义源脚本，提供源 API `2.0.0`，行为以 LX Music Desktop 2.12.6 为参照。

## 测试

在仓库根目录执行。协议测试只连接回环地址，需要 Python 3。

```sh
cargo test --locked --manifest-path tools/lx-probe/Cargo.toml
```

实测第三方源（墨澜 2.3.8）需要本地脚本、网络、FFmpeg 和 ffplay。驱动会校验脚本摘要，完整媒体 URL 只保存在内存中。

```sh
cargo build --locked --manifest-path tools/lx-probe/Cargo.toml
python3 tools/lx-probe/tests/protocol.py --molan-script 'test-lxjs/墨澜音乐源v2.3.8.js'
```

## 单独探测一个源

第二个参数是 LX 动作数组，传空数组可以只验证初始化。每行输出带编号，0 是归一化后的能力，其余编号与动作顺序一致。默认只输出结果 URL 的 origin，在脚本路径前传 `--full-url` 输出完整 URL。

```sh
jq '[.[] | select(.source == "wy")]' tools/lx-probe/fixtures/tracks.json |
  tools/lx-probe/target/debug/lx-probe tools/lx-probe/fixtures/minimal.js /dev/stdin
```

## 与 LX Music Desktop 的差异

- `window.lx` 可用，但没有浏览器 DOM、Electron Renderer 和 Node 全局对象（`require`、`process`、`Buffer`）。
- `lx.utils.buffer` 返回 `Uint8Array`，没有 Node `Buffer.prototype` 上的方法。
- `lx.utils.crypto` 基于 RustCrypto 和 `num-bigint`。`aesEncrypt` 只支持 `aes-{128,192,256}-{cbc,ecb}`，`rsaEncrypt` 只支持 1024 位公钥。
- `lx.request` 由 `reqwest` 发送，不跟随重定向。`timeout` 限制整次传输，最长 60 秒。不支持 `multipart`。

## 资源限制

| 对象 | 上限 |
|---|---|
| 脚本文件 | 1 MiB |
| IPC 帧 | 4 MiB |
| 加密、zlib 的输入与输出，随机字节 | 4 MiB |
| HTTP 响应体 | 512 KiB |
| 并发回调 | 32 |
| 虚拟机堆 / 栈 | 48 MiB / 1 MiB |
| 单步执行 | 2 秒 |
| 单阶段等待 | 12 秒（导入后的后台排空 5 秒） |

## `local` 源

- `lyric` 动作的主歌词是必填字符串，最长 51,200 字符。`tlyric`、`rlyric` 需短于 5,120 字符，`lxlyric` 需短于 8,192 字符，超出的可选字段置为 `null`。
- SealMusic 把 `lyric`、`tlyric`、`rlyric` 合并到同一条时间轴，忽略 `lxlyric`。
- `pic` 只接受 HTTP(S) 地址，封面下载上限 4 MiB，图片宽高上限 8192 像素。
