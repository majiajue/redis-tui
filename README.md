# Redis TUI

[![Trendshift](https://trendshift.io/api/badge/repositories/381124)](https://trendshift.io/repositories/381124)

Browse and troubleshoot standalone Redis and Redis Cluster from a terminal console. Find keys by prefix, page through collections, and rank memory-heavy keys within a bounded sample. Available as a macOS app and as clients for Bash and native Windows PowerShell.

[中文快速上手](#中文快速上手) · [Download Windows ZIP](./redis-tui-powershell.zip?raw=true) · [macOS app](#macos-app)

![Redis TUI key search and big-key ranking, captured from a disposable Redis cluster](docs/preview.png)

## Quick start

**Windows** · Download and extract the ZIP, then run `redis-tui.cmd`. This launcher uses Windows PowerShell and connects directly to Redis. The terminal prompts are in Chinese.

**Linux, WSL, or macOS** · Install Bash 4+ and `redis-cli`, then run the following. On macOS, use a Bash 4+ installation in place of the system Bash.

```bash
git clone https://github.com/majiajue/redis-tui.git
cd redis-tui
REDIS_CLI="$(command -v redis-cli)" bash bin/redis-tui.sh
```

Enter a standalone or cluster endpoint and credentials at the prompt. The client detects the server mode using `INFO server` or `CLUSTER INFO`. Start with `2` to search for a known prefix, or open `3` → `4` for Big Key Ranking.

### When Python is needed

| Client | Python 3 requirement |
| --- | --- |
| Bash over plain TCP on DB 0 | Optional. Install Python 3 to indent JSON previews. |
| Bash with TLS or a nonzero DB | Required. Python verifies the TLS certificate and confirms the database selection before sending commands. |
| PowerShell | No Python or `redis-cli` installation is needed. The client handles the Redis protocol, TLS, DB selection, and JSON in PowerShell and .NET. |

## macOS app

[Download the macOS universal ZIP](https://github.com/majiajue/redis-tui/releases/latest). The v1.1.0 ZIP uses a local signature. Copies downloaded from the web may be blocked by macOS Gatekeeper pending Developer ID signing and notarization. [Apple distribution guidance](https://developer.apple.com/documentation/security/notarizing-macos-software-before-distribution)

Extract the macOS ZIP and double-click **Redis TUI.app**. It opens the connection form in Terminal. Press **Tab** to fill in your address and credentials, then press **Enter** to connect. The universal app runs on Apple silicon and Intel Macs. It bundles the native read-only client and needs no installer, Rust, Python, `redis-cli`, or Docker to connect to an existing server.

To try the sample data, run `docker compose -f compose.demo.yml run --rm seed` from the repository root and connect to `redis://127.0.0.1:16380`. From the ranking screen, press **f** to enter the prefix `demo:`, then press **Enter** to sample. Press **b** to browse the sample keys.

### Build from source

Install Rust, Xcode Command Line Tools, and Python 3 on the build Mac. Run these commands from the repository root.

```bash
rustup target add aarch64-apple-darwin x86_64-apple-darwin
bash rust-preview/macos/package.sh
```

The build puts the ZIP in `rust-preview/target/macos/`. Set `MACOS_SIGN_IDENTITY` to a Developer ID Application identity when preparing an archive for Apple notarization. [Apple distribution guidance](https://developer.apple.com/documentation/security/notarizing-macos-software-before-distribution)

The bundled `redis-tui-rust` executable also accepts CLI options. Use `--url` for the endpoint, `--user NAME --askpass` for ACL authentication, or `--askpass` for the default user. Use `rediss://` for TLS and add `--ca-cert /path/to/ca.pem` for a custom CA. Use `--tls-name NAME` when the certificate name differs from the endpoint host. Cluster connections need access to `CLUSTER SLOTS` and to the primary addresses it advertises. Standalone detection also works with `INFO server`.

| Task | Controls |
| --- | --- |
| Connect or retry | Use **c** to open the connection form. On a connection error, edit the address or credentials and press **Enter** to retry. Use **Tab** to move between fields and **Ctrl+U** to clear a field. |
| Browse Keys | Use **b** to search, **f** for a literal prefix, **y** to cycle through types, or **g** to open an exact Key. Use **Enter** to inspect the selected result. |
| Inspect values | Strings show up to 64 KiB, with formatting for complete JSON arrays and objects. Use **← / →** to page through Hash, Set, List, ZSet and Stream, and **f** to filter Hash fields by literal text. |
| Switch standalone DBs | Use **d** and enter a DB number. Use **r** to refresh the new DB. Cluster uses DB 0. |
| Rank large Keys | Use **t** to open the ranking, **Enter** to sample, **n** to cycle between one and all primaries, and **s** for per-node sampling counts and stop status. **Esc** cancels scans and keeps partial results. |
| Explain sample memory | After a scan, press **m** for totals and share by the next colon-delimited namespace. Select a prefix and press **Enter** to sample it. Press **Backspace** to return to its parent. |
| Track growth in the same Keys | Press **a** to pin the current ranking as a baseline. Press **r** to remeasure those same Keys on their original nodes, and **Enter** on a result to inspect it. Press **A** to replace the baseline with the latest ranking. |
| Reuse connections | Use **p** to list named profiles and **S** to save the active connection. Start directly with `--profile NAME --askpass`. Profiles share the Bash and PowerShell format and the `REDIS_TUI_CONFIG_DIR` override. Passwords are entered for each connection. |

Use `--top 10` and `--samples-per-node 100` to set the ranking size and sample cap. Browse results are capped at 1,000 keys. Both scans use at most 50 rounds per node and 15 seconds overall. Collection pages contain up to 20 entries. Cursor results reflect the live collection. [Redis SCAN behavior](https://redis.io/docs/latest/commands/scan/)

Namespace totals include successful measurements across the whole sample. The view keeps up to 128 named groups and combines extra groups or prefixes longer than 256 bytes under **Other**. Rechecks use the pinned Top N without a new keyspace scan. Keys that are missing or could not be measured have their own status and are excluded from the net change. Baselines live in the current connection and DB session. Sizes use Redis `MEMORY USAGE` estimates. [Redis MEMORY USAGE behavior](https://redis.io/docs/latest/commands/memory-usage/)

## Try the demo

Run either command from the repository root. Docker Compose starts a disposable Redis instance, loads the same example data, and opens the selected client. Both demos provide their runtimes inside the containers.

```bash
# Bash
docker compose -f compose.demo.yml run --rm --build tui

# PowerShell
docker compose -f compose.demo.yml run --rm --build powershell
```

Press `1` and open `demo:order:1001` to see the JSON preview. Switch to DB 1 with `6`, then open the same key to see its archived value.

To try the Windows launcher with the sample data, start Redis with `docker compose -f compose.demo.yml run --rm seed`. Launch `redis-tui.cmd`, enter host `127.0.0.1` and port `16380`, and leave the password blank. Set `REDIS_TUI_DEMO_PORT` if that port is in use. Run `docker compose -f compose.demo.yml down` when finished.

## What you can do

| Task | Controls |
| --- | --- |
| Find keys | Use `2` for search, then filter by type or prefix, or show only non-expiring keys. Searches default to 2,000 results and 15 seconds. Press `r` to refresh or `q` to stop a running search. |
| Switch databases | Use `6` on standalone Redis. Lookup, search, ranking, and deletion use the selected DB. A new connection starts at DB 0, and switching DBs restores read-only mode. Redis Cluster uses DB 0. |
| Preview Strings | Open a String to see at most its first 64 KiB. Complete JSON objects and arrays are indented when the client can parse them. |
| Inspect collections | View Hash, Set, List, ZSet and Stream values in pages. Use `<` and `>` to navigate. In a Hash, `f` filters field names by literal text. |
| Investigate high memory use | Open `3` → `4`. Choose one or all primaries and a literal prefix, then set the per-node sample size and Top N. Use `s` to see each node's sample and measurement counts. The rank covers the measured sample. |
| Check server health | Open `3` for an instance or cluster overview, slow queries, and command and error statistics. Monitoring metrics cover the entire instance. |
| Reuse connections | Open `4` for named profiles with ACL usernames and TLS. TLS verifies the certificate name and supports system trust or a custom PEM CA. Passwords are entered at connection time and kept in the running session. |

New sessions start in read-only mode. When deletion is needed, enable writes for the current connection with `5` and `WRITE`. The deletion preview requires a separate `YES` confirmation.

Saved profiles can be opened with `bash bin/redis-tui.sh --profile "name"` or `.\powershell\redis-tui.cmd -Profile "name"`. Set `REDIS_TUI_CONFIG_DIR` to choose a profile directory.

## 中文快速上手

1. Windows 下载并解压 [PowerShell ZIP](./redis-tui-powershell.zip?raw=true)，双击 `redis-tui.cmd`。Linux、WSL 和 macOS 按上方 Bash 命令启动。
2. 输入单机或集群节点、端口和凭据。主菜单 `4` 可切换已保存的连接。单机下按 `6` 切换 DB，切换后自动回到只读。
3. 按 `2` 查 Key。输入结果序号查看详情。集合用 `<`、`>` 翻页，Hash 按 `f` 筛选字段名。String 最多预览前 64 KiB，并支持格式化完整的 JSON 对象和数组。
4. 按 `3` → `4` 查看大 Key 排行。可按主节点和前缀采样，按 `s` 核对覆盖范围和成功测量数。
5. 想用 Docker 一键体验 PowerShell 版，在仓库根目录运行 `docker compose -f compose.demo.yml run --rm --build powershell`。
6. macOS 用户解压后双击 [Redis TUI.app](#macos-app)，在终端连接 Redis。按 **b** 浏览 Key，按 **Enter** 查看所选 Key，按 **t** 回到大 Key 排行。

Bash 版使用 `redis-cli`。开启 TLS、切换到非零 DB 或格式化 JSON 时需要 Python 3。PowerShell 版用 PowerShell 和 .NET 完成这些功能，无需安装 Python 或 `redis-cli`。

集成测试使用 Bash 5.2、PowerShell 7.4 和容器内的 Redis 7.4 单机及集群。Windows PowerShell 5.1 和 WSL 启动器待实机验证。
