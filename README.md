# Linker

Linker 是面向小范围游戏联机的工具。新版采用 Rust 和自研中继与转发协议，通过本地浏览器操作房间和查看线路状态。

[需求与架构](docs/architecture.md)记录了联机流程、选路、加密和验收目标。

## 运行

```sh
cargo run --locked
```

运行后会打印本地地址并打开默认浏览器。使用 `cargo run --locked -- --no-open` 可以手动打开打印的地址。关闭标签页后进程仍在运行，在启动时的终端按 `Ctrl+C` 退出。

当前版本提供本地界面入口。首个联机版本计划支持创建房间、通过邀请加入，以及 Minecraft 联机。

## 旧版 Java

[旧版源码](https://github.com/zedoCN/Linker/tree/legacy/java)和 [v2.1 发布包](https://github.com/zedoCN/Linker/releases/tag/jar)仍可访问。

## 启动测试中继

```sh
cargo run --locked --bin linker-relay -- 127.0.0.1:7443 relay-cert.pem relay-key.pem
```

中继使用 QUIC，证书需与客户端访问的主机名匹配。末尾可选填最大接入数和每路转发单方向的每秒字节限制。
