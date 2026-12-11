# Linker

Linker 是面向小范围游戏联机的工具。新版采用 Rust 和自研中继与转发协议，通过本地浏览器操作房间和查看线路状态。

[需求与架构](docs/architecture.md)记录了联机流程、选路、加密和验收目标。

## 运行

```sh
cargo run --locked
```

运行后会打印本地地址并打开默认浏览器。使用 `cargo run --locked -- --no-open` 可以手动打开打印的地址。关闭标签页后进程仍在运行，在启动时的终端按 `Ctrl+C` 退出。

当前版本可经中继开房、邀请加入并转发游戏 TCP 连接与 UDP 数据报。每台客户端独立接入，可使用 QUIC 或 TCP/TLS。房间页可查看房间与成员的流量、延迟及接入线路。换线期间游戏可能断开，Linker 恢复接入后可以用原游戏地址重新连接。

## 旧版 Java

[旧版源码](https://github.com/zedoCN/Linker/tree/legacy/java)和 [v2.1 发布包](https://github.com/zedoCN/Linker/releases/tag/jar)仍可访问。

## 启动测试中继

```sh
cargo run --locked --bin linker-relay -- 127.0.0.1:7443 relay-cert.pem relay-key.pem
```

中继在同一地址和端口同时监听 UDP/QUIC 和 TCP/TLS。测试证书的 SAN 需包含客户端访问的主机名或 IP。末尾可选填最大接入数和每路转发单方向的每秒字节限制。在不同机器测试时，使用测试网络上可达的地址并放通该端口的 UDP 与 TCP。当前接入协议为 `linker-relay/5`，客户端和中继需同步升级。

中继的字节限制按每个成员通道、每个方向计算，TCP 和 UDP 共享。可追加 `--udp-priority 60` 配置争抢时 UDP 的优先份额（0–90%），追加 `--udp-max-age-ms 50` 配置 UDP 在中继通道接收队列内的最长等待（1–1000 毫秒）。空闲额度可以互借，详见[共享带宽调度](docs/architecture.md#共享带宽调度)。

房主启动客户端并指定中继。私有测试证书的信任锚通过 `--relay-ca` 导入。公开受信的证书可省略该选项。

```sh
cargo run --locked -- --relay 127.0.0.1:7443 --relay-ca relay-cert.pem
```

在浏览器选择 TCP 或 UDP，填写房主游戏服务的地址，例如 `127.0.0.1:25565`，创建房间并复制邀请。单个房间可配置多条映射。加入端启动 Linker 后粘贴邀请，将对应映射显示的本机地址填进游戏。两端使用私有中继证书时都需要导入相同的信任锚。同一台机器模拟两个客户端时，各自通过 `--identity <独立文件>` 使用不同设备身份。

可在开房或加入的接入设置中填写 TCP 接入连接数，留空沿用启动参数。客户端可用 `--tcp-links 2` 为本机 TCP/TLS 接入启用并行连接（1–4，默认 1）。单连接受限时可提高吞吐，整条线路或中继通道已满时没有额外带宽。每条连接占用一个中继接入名额，慢连接会拖累整组，任一连接中断需整组重接。QUIC 不受此选项影响。

如果上传跑满后游戏延迟明显升高，可在接入设置中填写「每成员上行限速」（KiB/s，默认留空）。建议先试实测可用上行的 80%，房主还需按同时活跃的成员数分摊。本机按成员分别给 TCP 和 UDP 分配同一份发送额度。诊断里可查看上行限速丢弃次数。

「自动」和「优先 UDP」均先尝试 QUIC，接入失败或连续两次探测超时后尝试 TCP/TLS。「自动」还会根据持续丢包、高延迟和抖动主动降级。切到 TCP 后冷却 10 秒，再探测候选 QUIC，连续两个窗口稳定才切回。若希望自己决定何时重试，可选「优先 UDP」。在诊断面板切到「仅 TCP」会停用本机到中继的 UDP，包括后台探测。

在「成员与线路诊断」中可以查看自动选路状态、最近一次 QUIC 探测窗口及当前 TCP/TLS 连接数。展开成员的映射可查看最近 60 次端到端可靠探测在 50、100、200 ms 内的回显率。游戏数据包的限时回显率需用回显探针单独测量。

### 朋友中继

开放中继允许客户端直接接入，房间仍由房主授权。朋友中继可重复指定 `--allow-client-cert` 添加成员的 Ed25519 自签名客户端证书，两个接入协议共用公钥白名单。每台设备保管自己的准入私钥。

```sh
cargo run --locked --bin linker-relay -- 127.0.0.1:7443 relay-cert.pem relay-key.pem --allow-client-cert friend-cert.pem
cargo run --locked -- --relay 127.0.0.1:7443 --relay-ca relay-cert.pem --client-cert friend-cert.pem --client-key friend-key.pem
```

### 模拟单侧回退

```sh
cargo test --locked --test failover -- --nocapture
```

测试在回环网络给 B 侧双向 UDP 注入丢包与延迟，验证负载下主动切换到双 TCP 和稳定后恢复 QUIC，再完全切断 B 的 UDP。从断流开始，5 秒内用 B 的新游戏 TCP 连接和原 UDP 映射通过 TCP/TLS 完成双向收发。A 和另一名访客保持原 QUIC 接入，健康访客的原游戏连接继续收发。

## 模拟验证 TCP 转发

以下测试启动临时回显服务、受控 QUIC 中继和两个客户端，比较直连与经过 Linker 的结果。

```sh
cargo test --locked --example tcp-probe -- --nocapture
```

手动测试时，在房主电脑启动回显服务，把 `127.0.0.1:25565` 配为房间的游戏目标。加入者把界面显示的游戏地址传给探针，下例用 25566 举例。末尾两个可选参数是轮数和超时毫秒。

```sh
cargo run --locked --example tcp-probe -- serve 127.0.0.1:25565
cargo run --locked --example tcp-probe -- probe 127.0.0.1:25566 64 500
```

探针每写一次就读回并核对内容，再写下一次。它输出序号、字节偏移、双向字节数和 RTT，然后验证一段连续写入的数据流。回显服务记录实际读写片段的长度和字节偏移，便于和探针结果逐段核对。

## 模拟验证 UDP 数据报

先在房主电脑启动 UDP 回显服务，把 `127.0.0.1:25565` 配为房间的 UDP 映射目标。加入者把界面显示的 UDP 地址传给探针，下例用 25566 举例。

```sh
cargo run --locked --example udp-probe -- serve 127.0.0.1:25565
cargo run --locked --example udp-probe -- probe 127.0.0.1:25566 30 500 3 20,64,512,900
```

探针参数依次是每来源轮数、单轮超时毫秒、来源数、报文字节数列表。结果给出各来源的发包、回包、超时、迟到或重复数及 RTT 分位数。报文来源、长度或内容发生错配时，探针会报错。把探针指向回显服务自身地址可采集直连基线。

UDP 映射可设最大报文字节数和空闲时间。实际可用大小同时受接入线路限制，可在房间诊断里查看。下面的自动测试覆盖 TCP 与多条 UDP 映射共存、来源隔离、空闲回收、超限计数及 QUIC 与 TCP/TLS 混合接入。

```sh
cargo test --locked --example udp-probe
cargo test --locked --test udp
```

## 性能与压缩

构建发布版后可用 `python3 examples/shared-load.py` 同时压测同一通道内的 TCP 和 UDP，输出每方向吞吐、p95 及 50、100、200 ms 限时回显率。逐连接限速、单侧弱网和上行调度的对照见[共享带宽压测](docs/shared-performance.md)。

开房时可逐条调整 TCP 块尺寸、UDP 报文上限，并选用 LZ4 或保持默认关闭。线路视图显示本机到中继的收发，成员诊断显示各映射的有效载荷、编码后字节和编解码耗时。

```sh
cargo run --release --locked --example perf-probe -- --path both --corpus both --chunk 1024,8192 --compression both --min-bytes 256
```

探针在回环网启动实际中继和房间，用并发回显负载测量有效吞吐及小包尾延迟。参数和本地基线见[性能基线](docs/performance.md)。已开房后也可直接测量 TCP／UDP 游戏地址，见[跨网探针记录](docs/wan-performance.md)。
