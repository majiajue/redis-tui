# Redis TUI

[![Trendshift](https://trendshift.io/api/badge/repositories/381124)](https://trendshift.io/repositories/381124)

Browse keys and diagnose standalone Redis, Redis Cluster, and Redis Sentinel from your terminal. Find keys by prefix, page through collections, and rank memory-heavy keys by node within a bounded sample. The Rust client for macOS, Linux and Windows can also migrate a live cluster or delete one confirmed key. Bash and native Windows PowerShell clients are also available.

[Downloads](https://github.com/majiajue/redis-tui/releases) · [Quick start](#quick-start) · [中文快速上手](#中文快速上手) · [Windows executable](#windows-executable) · [PowerShell ZIP](./redis-tui-powershell.zip?raw=true) · [macOS app](#macos-app) · [Linux executable](#linux-executable)

## Screenshots

![F10 migration preflight shows 1,020 keys in orders-east and confirms that the target cluster orders-west is empty.](docs/screenshots/01-f10-live-migration.png)

![All three shards have synced with zero lag. With writes paused, 1,020 keys passed value and TTL checks before manual cutover.](docs/screenshots/02-sync-and-cutover.png)

![The 80×25 Windows console layout highlights the selected key and keeps memory usage, TTLs and keyboard shortcuts visible.](docs/screenshots/03-windows-console.png)

## What's new in v1.37.0

- **[F10 live cluster migration](#migrate-in-the-rust-tui)** — Choose saved source and target connections in the Rust TUI. Follow full sync by shard, incremental lag in bytes, and pending writes. RedisShake runs in Docker and copies into an empty Redis 7+ cluster. The source stays online. Pause application writes for the final key count, value and TTL checks, then switch traffic manually.
- **[Windows console layout](#windows-executable)** — A high-contrast selection bar, aligned Chinese fields and a fixed **F10** shortcut keep the current action visible in classic 80×25 CMD and Windows PowerShell windows. Wider windows add connection guidance and relative memory bars.

[Download v1.37.0 for macOS, Linux, or Windows](https://github.com/majiajue/redis-tui/releases/tag/v1.37.0) · [Windows x64 ZIP](https://github.com/majiajue/redis-tui/releases/download/v1.37.0/Redis-TUI-1.37.0-windows-x86_64.zip)

## Quick start

**Rust** · Open [Redis TUI.app](#macos-app) on macOS or [redis-tui-rust.exe](#windows-executable) on Windows. On [Linux](#linux-executable), run `./redis-tui-rust --connection-form` from the extracted directory. Enter a Redis URL or select a saved connection, then press **Enter**. Press **b** to browse keys or **h** to open node status.

**Windows PowerShell** · Download and extract the PowerShell ZIP, then run `redis-tui.cmd`. This launcher uses Windows PowerShell and connects directly to Redis. The terminal prompts are in Chinese.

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

## Windows executable

Extract the Windows x64 Rust ZIP and double-click **redis-tui-rust.exe** on Windows 10 or 11. The console opens your connection form or saved connections. The executable runs directly with the Windows system libraries and uses the same controls as the macOS and Linux Rust clients.

For **F10** migration, run the Rust executable in CMD or Windows PowerShell. The separate PowerShell script has its own menus. Use at least 80 columns and 25 rows for comfortable viewing. The migration screen requires 64×20 or larger. Resizing below that limit hides the controls while replication continues. Normal browsing requires no Docker installation.

On Windows Server, extract the **entire ZIP** and try **Start-Redis-TUI.cmd** if the window closes immediately. It runs the executable in the foreground and shows the error, exit code and Windows version for up to 15 seconds on failure. For a persistent console, open PowerShell in the extracted folder and run `.\redis-tui-rust.exe --connection-form`. Use **Ctrl+C** to quit, **Esc** to leave the initial connection form, or **q** from the ranking screen. Normal exit closes the client without a pause.

Build a Windows x64 ZIP and its SHA-256 checksum from the repository root with Docker Buildx.

```bash
docker buildx build --file rust-preview/windows/Dockerfile --output type=local,dest=rust-preview/target/windows rust-preview
```

## Linux executable

Use `uname -m` to select the `x86_64` or `aarch64` archive. The executable is statically linked and runs directly from the extracted directory. This example verifies the x86-64 archive using `SHA256SUMS` from the same release.

```bash
awk '$2 == "Redis-TUI-1.37.0-linux-x86_64.tar.gz"' SHA256SUMS | sha256sum -c
tar -xzf Redis-TUI-1.37.0-linux-x86_64.tar.gz
./Redis-TUI-1.37.0-linux-x86_64/redis-tui-rust --connection-form
```

The Linux and macOS clients use the same controls and options. On Linux, TLS uses the system trust store or the CA supplied by `--ca-cert`.

To build an archive with Docker Buildx, run the following from the repository root. Use `linux/arm64` and a separate output directory for an ARM64 build.

```bash
docker buildx build --platform linux/amd64 --file rust-preview/linux/Dockerfile --output type=local,dest=rust-preview/target/linux/amd64 rust-preview
```

## macOS app

[Download the macOS universal ZIP](https://github.com/majiajue/redis-tui/releases/latest). The v1.37.0 ZIP uses a local signature. Gatekeeper can block downloads until they have a Developer ID signature and a notarization ticket. [Apple distribution guidance](https://developer.apple.com/documentation/security/notarizing-macos-software-before-distribution)

Extract the macOS ZIP and double-click **Redis TUI.app**. The universal app runs on Apple silicon and Intel Macs. It bundles the native client and needs no installer, Rust, Python, `redis-cli`, or Docker to connect to an existing server.

Starting with v1.4, Terminal opens your saved connections when available and highlights the last successful one. Press **Enter** to open that profile or **n** to enter a new address. In the connection form, press **Tab** to fill in your address and credentials, then press **Enter** to connect.

To try the sample data, run `docker compose -f compose.demo.yml run --rm seed` from the repository root and connect to `redis://127.0.0.1:16380`. From the ranking screen, press **f** to enter the prefix `demo:`, then press **Enter** to sample. Press **b** to browse the sample keys.

### Build from source

Install Rust, Xcode Command Line Tools, and Python 3 on the build Mac. Run these commands from the repository root.

```bash
rustup target add aarch64-apple-darwin x86_64-apple-darwin
bash rust-preview/macos/package.sh
```

The build puts the ZIP and its SHA-256 checksum in `rust-preview/target/macos/`. See the [release guide](docs/releasing.md) to sign and notarize a distribution build.

The bundled `redis-tui-rust` executable also accepts CLI options. Use `--url` for the endpoint, `--user NAME --askpass` for ACL authentication, or `--askpass` for the default user. Use `rediss://` for TLS and add `--ca-cert /path/to/ca.pem` for a custom CA. Use `--tls-name NAME` when the certificate name differs from the endpoint host. Cluster connections need access to `CLUSTER SLOTS` and to the primary addresses it advertises. Standalone detection also works with `INFO server`.

| Task | Controls |
| --- | --- |
| Connect or retry | Use **c** to open the connection form. On a connection error, edit the address or credentials and press **Enter** to retry. Use **Tab** to move between fields and **Ctrl+U** to clear a field. |
| Test a connection | Press **F4** in the connection form to check discovery and the routes from this client. Press **Esc** to edit the form or **Enter** to connect. |
| Open a saved timeline | Press **F3** from the connection form or named connections, paste the report path, and press **Enter**. Press **F3** again in replay to switch reports. |
| Compare two saved reports | Press **F6** from the connection form, named connections, or offline replay. Enter the earlier report path, then the later one. Use **/** to search the comparison and **Esc** to return. |
| Save linked reports for later comparison | After sampling or reading node status, press **Shift+E**. Fill in the series, key path, and JSON path. Use **F2** to create a new key file or reuse an existing key. Press **Enter** to save the report. |
| Migrate between clusters | Press **F10** from login, saved connections, ranking or node status. [Check migration prerequisites](#plan-a-live-migration) before starting. |
| Browse Keys | Use **b** to search, **f** for a literal prefix, **y** to filter by type, and **g** to open an exact Key. Press **]** to continue or **[** to revisit a cached batch. Use **Enter** to inspect the selected Key. |
| Delete a key | From the value view press **x** or **Delete**, then type **DELETE** and press **Enter**. This removes the entire key, including every field or entry. **Esc** cancels. |
| Verify Keys before a rollout | From ranking, sampling scope, Key browsing, or node status, press **F7** and paste the rules file path. Use **f** to filter outcomes, **Enter** to inspect expected and observed values, and **e** to save a redacted result. |
| Compare rollout checks across environments | Press **F9** from the Key verification results. Choose a named connection or enter another endpoint, then use **x** to show differing rule outcomes and **Enter** to inspect both readings. |
| Inspect cluster topology | Use **o** to see reported primaries, replicas and slot coverage. Use **F5** to refresh the map through known nodes. |
| Diagnose nodes | Use **h** for instance-level memory, throughput, clients and replication. Press **r** to refresh, or select a node and press **Enter** for its latest slow log entries. |
| Monitor nodes continuously | In node status or replication and persistence, use **L** to toggle automatic refresh and **I** to cycle through 5, 10 and 30 seconds. Polling runs in node status, replication and persistence, and the timeline. |
| Capture evidence automatically | Press **F8** in live monitoring and choose an existing local directory. Two consecutive automatic readings with the same problem on the same node trigger a redacted report. Press **F8** again to stop capture. |
| Review earlier readings | Press **T** from node status or replication and persistence. Use **F** to show only anomalous rounds, **Enter** to inspect node readings, **Home** for the latest round, and **e** to export. |
| Diagnose replication and persistence | From node status, press **j** for the selected node's replica acknowledgments, upstream link or full sync, RDB saves, and AOF writes. Use **↑ / ↓** to switch nodes and **r** to refresh. |
| Profile Redis commands | In the node view, press **i** for command statistics. Use **s** to sort by server execution time, calls, or P99. Press **r** for an interval reading and **v** to toggle back to cumulative totals. |
| Investigate latency spikes | In node status, select a node and press **v** for recorded latency events. Press **Enter** for the selected event's history, **r** to refresh, or **e** to export the redacted readings. |
| Investigate connection pressure | In node status, select a node and press **w**. Use **Tab** to switch between name, source, blocked clients, and output buffers. Press **r** for changes since the last successful reading. |
| Share incident evidence | Press **e** after sampling or reading node status. Save the redacted JSON file locally. |
| Inspect values | Strings show up to 64 KiB, with formatting for complete JSON arrays and objects. Use **← / →** to page through Hash, Set, List, ZSet and Stream, and **f** to filter Hash fields by literal text. |
| Find text in a preview | From a String, JSON, or pending Stream message preview, press **/** to find literal, case-sensitive text. Use **n / N** for the next or previous match, **Page Up / Page Down** to scroll, and **Home / End** to reach the start or end. Searches use the text already loaded, including any truncation shown in the preview. |
| Diagnose Stream consumers | Inside a Stream Key, press **g** for consumer groups and **Enter** for pending messages. Use **← / →** to page and **Enter** again to preview the selected message. Press **P** to enter a group name directly. |
| Switch standalone DBs | Use **d** and enter a DB number. Use **r** to refresh the new DB. Cluster uses DB 0. |
| Inventory DBs and shards | Press **D** to list populated DBs on standalone and Sentinel connections or Key counts by cluster primary. Use **Enter** on a row to browse that DB or shard with the current filters. |
| Rank large Keys | Use **t** to open the ranking, **Enter** to sample, **n** to cycle between one and all primaries, and **s** for per-node sampling counts and stop status. **Esc** cancels scans and keeps partial results. |
| Find large Keys by expiration | Use **u** to open the expiration breakdown. This starts a bounded scan if the current sample has no TTL readings. Select a group and press **Enter** for its Top N. Press **Enter** on a Key for live details. |
| Explain sample memory | After a scan, press **m** for totals and share by the next colon-delimited namespace. Select a prefix and press **Enter** to sample it. Press **Backspace** to return to its parent. |
| Track growth in the same Keys | Press **a** to pin the current ranking as a baseline. Press **r** to remeasure those same Keys on their original nodes, and **Enter** on a result to inspect it. Press **A** to replace the baseline with the latest ranking. |
| Reuse connections | Use **p** to list named profiles, **/** to filter by name or address, and **S** to save the active connection. From a selected profile's form, **Esc** returns to the same list. Start directly with `--profile NAME --askpass`. Profiles share the Bash and PowerShell format and the `REDIS_TUI_CONFIG_DIR` override. Passwords are entered for each connection. |

Use `--top 10` and `--samples-per-node 100` to set the ranking size and sample cap. Browse results are capped at 1,000 keys. Both scans use at most 50 rounds per node and 15 seconds overall. Collection pages contain up to 20 entries. Cursor results reflect the live collection. [Redis SCAN behavior](https://redis.io/docs/latest/commands/scan/)

Namespace totals include successful measurements across the whole sample. The view keeps up to 128 named groups and combines extra groups or prefixes longer than 256 bytes under **Other**. Rechecks use the pinned Top N without a new keyspace scan. Keys that are missing or could not be measured have their own status and are excluded from the net change. Baselines live in the current connection and DB session. Sizes use Redis `MEMORY USAGE` estimates. [Redis MEMORY USAGE behavior](https://redis.io/docs/latest/commands/memory-usage/)

Expiration groups use the TTL at measurement time and the same prefix, node selection, and sample limits as the large-Key ranking. Groups cover persistent Keys, up to 1 hour, over 1 hour through 24 hours, and over 24 hours. Keys that disappear between the memory and TTL reads or whose TTL is unavailable have separate groups. Each group's memory share is based on the measured sample. This view needs the `PTTL` ACL permission. [Redis PTTL behavior](https://redis.io/docs/latest/commands/pttl/)

The Stream group list distinguishes messages still waiting for delivery from delivered messages awaiting acknowledgment. An unavailable lag appears as a dash. The client checks the group count before listing and skips the list when the Stream reports more than 128 groups. Pending pages show 20 entries with consumer, time since delivery, and delivery count. The preview indicates when a pending ID has no remaining message content. [Redis XINFO GROUPS](https://redis.io/docs/latest/commands/xinfo-groups/) · [Redis XPENDING](https://redis.io/docs/latest/commands/xpending/)

Node diagnostics use `INFO` on the standalone server or on the known cluster primaries and replicas. The first reading shows cumulative counters. Consecutive successful readings on the same Redis process show interval changes. An absent or reset counter has no interval value. The probe time includes connection setup and the read. [Redis INFO reference](https://redis.io/docs/latest/commands/info/)

Automatic refresh is off when you open the monitor. Once enabled, the delay starts after each completed round. The terminal remains interactive during the read and shows the most recent completed results. A failed read shows the failure in place of the previous metrics, and a recovered or restarted instance begins with cumulative counters. Sentinel rechecks the primary before every round. In Redis Cluster, use **F5** to refresh membership if the status shows a role change. [Redis INFO reference](https://redis.io/docs/latest/commands/info/) · [Redis Sentinel client specification](https://redis.io/docs/latest/develop/reference/sentinel-clients/)

The monitoring timeline keeps the latest 120 completed manual or automatic rounds for the current connection and DB. It continues collecting while you view an earlier round. Each round counts all targeted nodes and retains details for up to 64, prioritizing failures and role, process, replication, or persistence events. A successful connection or DB switch starts a new timeline. Cluster topology and Sentinel primary changes stay visible in the same timeline.

DB and shard inventory uses the `Keyspace` section of the same `INFO` readings. It shows total Keys, Keys with and without expiration, and the reported average TTL when available. Press **r** to refresh. Cluster totals cover DB 0 on successfully read primaries and show the slot coverage of the current topology. An unavailable reading appears as a dash. Browsing starts the usual bounded scan after Redis accepts the selected DB. Choosing a different DB on standalone or Sentinel connections requires `SELECT` permission. [Redis INFO reference](https://redis.io/docs/latest/commands/info/)

Key browsing keeps the last five result batches. Revisiting them makes no Redis requests. Each new batch resumes the saved node cursor and reads at most 1,000 distinct matches, 50 `SCAN` calls per node and 15 seconds of work. The status shows whether a node finished, paused at a limit, failed, or has yet to be scanned. **Esc** stops the current batch and keeps any results already received. **r** starts a fresh search. A changed prefix, type, DB, or node selection starts a new scan. If the active node disconnects, its status shows the failure and any remaining nodes can still be read. Batches reflect the live keyspace, and duplicate suppression covers the cached batches. [Redis SCAN reference](https://redis.io/docs/latest/commands/scan/)

Replication and persistence reuse the same reading. On a primary, unacknowledged bytes are the difference between its offset and the offsets last acknowledged by online replicas, with the number of comparable offsets shown. ACK age is elapsed time since acknowledgment. The persistence view shows Redis's reported RDB save and AOF write states. Missing fields display a dash. Both sets of metrics are included in incident reports, without replication addresses or IDs. [Redis INFO reference](https://redis.io/docs/latest/commands/info/)

The slow log reads up to 20 entries from the selected node. Its display contains command names, server timestamps, IDs, and execution times. Redis includes command arguments and client details in the response, and the app discards them before storing the displayed rows. [Redis SLOWLOG GET reference](https://redis.io/docs/latest/commands/slowlog-get/)

Command statistics read `INFO commandstats`, `INFO server`, and `INFO latencystats` on the selected instance. The interval view subtracts counters from consecutive readings of the same Redis process. A detected restart, counter reset, or missing process identity returns the view to cumulative totals. P99 comes from Redis's cumulative latency statistics, measured in microseconds, and is shown as unavailable when Redis omits it. [Redis INFO reference](https://redis.io/docs/latest/commands/info/)

### Check a connection before switching

Press **F4** from the connection form to check the form's credentials, TLS settings, and cluster or Sentinel discovery. The test keeps the active session and saved profiles intact. For a cluster, it shows slot coverage and the result for each tested primary, including mapped addresses when configured.

```bash
redis-tui-rust --profile prod-cache --password-env REDIS_PASSWORD --check-connection
```

The JSON uses report-local node aliases and excludes addresses, credentials, paths, and raw server errors. After discovery, the test sends one `PING` per tested node with up to four concurrent probes, at most 64 nodes, and an eight-second budget. A `ping_denied` result means the authenticated Redis connection responded with an ACL denial. The check covers connection and discovery. Permissions for browsing keys or exporting diagnostics depend on the commands those features use. [Redis PING](https://redis.io/docs/latest/commands/ping/)

Exit code **0** means the tested routes responded and any cluster slots are fully covered. **2** means discovery worked and some probes or routes were incomplete. **1** indicates a setup, discovery, or output failure. The JSON identifies failures such as rejected credentials, certificate errors, unavailable routes, and unknown Sentinel services.

### Server latency events

From node status, press **v** to see each event's latest latency, peak since Redis started or the event was reset, and the time of the latest spike. Press **Enter** for up to 160 retained measurements. The history bars are scaled to the peak of the retained measurements. [LATENCY LATEST](https://redis.io/docs/latest/commands/latency-latest/), [LATENCY HISTORY](https://redis.io/docs/latest/commands/latency-history/)

For Redis ACL users, the event view uses `+latency|latest` and the history view uses `+latency|history`. When the event list is empty, the client tries `CONFIG GET latency-monitor-threshold` to distinguish disabled monitoring from an empty recording. The configuration lookup is optional. Press **e** or **Shift+E** to include the view in an incident report with a node alias. [Redis latency monitoring](https://redis.io/docs/latest/operate/oss_and_stack/management/optimization/latency-monitor/)

### Connection pressure

From the Rust TUI, open node status with **h**, select a node, and press **w**. Use **Tab** to cycle through client names, source hosts, blocked connections, and output buffers. Press **r** for a fresh reading and compare it with the previous successful reading of the same Redis process. In a group view, press **s** to rank by the magnitude of the connection-count change. A restart or unavailable process identity starts a fresh baseline.

The view reads `INFO` to check the connection count and `CLIENT LIST` on demand. It limits inspection to 5,000 connections and a 4 MiB response. Source groups omit ephemeral ports. The blocked view uses the client's blocking flag and labels idle time separately. [Redis CLIENT LIST](https://redis.io/docs/latest/commands/client-list/)

### Incident reports

In the TUI, **e** exports the current sample, node readings, and any completed growth comparison. Export from the slow-log screen to include its command names and timing. From the command statistics screen, the report includes up to 50 commands by time consumed for each available period. Export uses the readings already in memory. It creates a new local file and refuses to overwrite an existing one.

If the session has monitoring rounds, the export includes `health_history` in chronological order. It records completion times, manual or automatic source, routing changes, node counts and omitted details. Historical failures remain in the timeline after recovery. The top-level `has_gaps` describes the current snapshot. Historical and current node readings share report-local aliases.

For an automated snapshot, use the bundled executable or build it with Cargo. This example runs against the Compose demo.

```bash
cargo build --release --locked --manifest-path rust-preview/Cargo.toml
./rust-preview/target/release/redis-tui-rust --url redis://127.0.0.1:16380 --prefix demo: --report > incident.json
```

Add `--with-ttl` to include expiration groups and their redacted Top N. When a requested TTL read fails, the report keeps the memory measurement, marks the TTL as unavailable, and exits with code **2**. Ordinary ranking samples read memory usage only.

For an authenticated connection, pass `--user NAME --password-env VAR` with an existing password environment variable. The report goes to standard output. Exit code **0** indicates that the requested measurements succeeded within the declared scan limits. Code **2** indicates a usable report with gaps such as denied commands, failed measurements, or unavailable slots. A fatal setup or output error exits with code **1**. The per-node status and cursor flag show which scans reached the end.

The versioned JSON replaces node addresses, Key names, and namespaces with aliases scoped to that report. It excludes values, credentials, slow log arguments, and raw Redis errors.

### Capture evidence automatically

Press **F8** in node status, replication and persistence, or the live timeline. Paste the path to an existing local directory and press **Enter**. If automatic polling is off, it starts at the current refresh interval. Capture runs while you stay in those views. **F8** stops capture, and stopping polling with **L** or leaving live monitoring also disarms it.

Reports trigger after two consecutive automatic readings show the same problem on the same node. Triggers cover probes taking at least 500 ms, increasing evictions, disconnected replication, persistence failures, and failed node reads. ACL denials and cancelled reads are excluded. Probe time covers the client's Redis status read, so it can reflect network delay. The same kind of problem has a five-minute cooldown after a report is saved. A failed write can be retried after 30 seconds while the problem persists.

Files named `redis-tui-auto-*.json` contain the trigger round, counts by problem type, and the existing redacted health timeline. Open them with **F3** or `--replay-report`, or compare them with **F6**. The capture reuses the monitoring observations and writes the report in the background. File creation preserves existing files.

### Replay a saved timeline

Open a TUI export that contains `health_history`. From the startup connection form or saved connections, press **F3**, paste the path to the JSON file, and press **Enter**. Paths can contain spaces or be surrounded by double quotes, as in Windows Explorer's **Copy as path**. Press **F3** in replay to switch reports. Press **Esc** from the timeline to return to the form or saved connections.

To launch replay directly from a terminal, use the command below. Press **Esc** from the timeline to exit. Both entry points read the local file and display the report's node aliases without connecting to Redis.

```bash
redis-tui-rust --replay-report incident.json
```

Press **F** to show rounds with slow probes, evictions, failed reads, replication link failures, persistence errors, role or process changes, or routing changes. Press **Enter** to inspect the selected round. Elapsed times are relative to the first retained round. Replay supports timeline exports from v1.26.0 and accepts reports up to 16 MiB.

### Compare incident reports offline

Press **F6** from the connection form, named connections, or offline replay. Paste the earlier JSON path and press **Enter**, then repeat for the later report. Scroll with the arrow keys or **Page Up** and **Page Down**. Use **/** to search, **n** and **N** to navigate matches, and **F6** to start another comparison.

To capture reports for comparison entirely in the TUI, press **Shift+E** after sampling or reading node status. Choose a series for the deployment and a path in a private directory for its correlation key. Press **F2** to create the 32-byte key once. Reuse that file and series for the next capture, and use the same sampling prefix for Top N comparisons. The current connection remembers the series and key path until you reconnect. Press **Enter** to save under a new JSON filename. Press lowercase **e** for an ordinary report with local aliases.

Keep the key file with your local credentials and share only the JSON reports. Linked exports can match entries within the same series, connection mode, and DB. The following commands produce compatible reports from the CLI.

```bash
umask 077
openssl rand -out incident-link.key 32
redis-tui-rust --report --profile prod-cache --prefix orders: \
  --report-link-key incident-link.key --report-series prod-orders > before.json
# Capture after.json with the same options after making the operational change.
redis-tui-rust --compare-reports before.json after.json
redis-tui-rust --compare-reports before.json after.json --diff-json > changes.json
```

The comparison reads two local files of up to 16 MiB each. It needs neither a Redis connection nor the correlation key. It shows the two sample scopes and pairs linked node readings by endpoint. It subtracts evictions and rejected connections only when both readings are from the same Redis process and the counter has not decreased. Key memory changes cover Keys found in both Top N lists with the same prefix and memory measurement settings. Keys that fall out of a sample may still exist. Older or unlinked reports show the two overviews side by side.

Linked reports with complete Keyspace readings also show changes in total and expiring Keys per DB. A DB absent from a complete reading is counted as empty. Older snapshots that lack Keyspace data and partial readings leave database changes unavailable.

Comparison exit code **0** indicates aligned reports with matching node coverage. Code **2** indicates that the output is usable with gaps, limited linkage, or different capture settings. Invalid files and output errors exit with code **1**.

### Check exact Keys from a file

Save the Keys from an alert or runbook in a local JSON array, then use `--inspect-keys` to collect the type, remaining TTL, and estimated memory for each entry. Use a JSON string for a UTF-8 Key or `{"hex":"00ff"}` for binary bytes. The file can contain up to 200 entries, 4 KiB per Key and 1 MiB overall. Passwords can come from the existing `--password-env` and `--sentinel-password-env` options.

```bash
printf '%s\n' '["orders:12345", "orders:12346", {"hex":"00ff"}]' > keys.json
redis-tui-rust --profile prod-cache --password-env REDIS_PASSWORD \
  --inspect-keys keys.json > key-audit.json
```

The JSON report uses `key-001`, `key-002`, and so on in input order. It includes connection mode, DB, per-report node aliases and per-field statuses. The audit reads `TYPE`, `TTL`, and `MEMORY USAGE` with five samples. A remaining TTL of `-1` means the Key has no expiry. The audit uses up to four concurrent reads and a 15-second read budget after connecting. Cluster redirects use the same routing as the TUI. [Redis TTL](https://redis.io/docs/latest/commands/ttl/) · [Redis MEMORY USAGE](https://redis.io/docs/latest/commands/memory-usage/)

Exit code **0** covers successful checks and confirmed missing Keys. Code **2** means the JSON contains gaps, such as denied commands or a deadline. Code **1** indicates invalid input, connection setup failure, or output failure. The report contains metadata and aliases only. Keep the input list local for mapping aliases to Keys.

### Verify Keys during a rollout

Press **F7** on a connected ranking, sampling scope, Key browsing, or node status screen to check a rules file against the current connection and DB. Press **f** to cycle through all entries, confirmed mismatches, indeterminate checks, and passes. **Enter** compares each expected value with its observation. **r** reloads and checks the current file, **F7** opens a different file, and **e** saves results with aliases in a new JSON file. Key names are visible in the local interface and replaced with aliases in the export.

From a verification result, press **F9** to enter the name of a second saved connection or leave the name blank to fill out a connection form. Enter that environment's credentials in the form. Both endpoints and their respective DBs are checked against the same already imported rules. The current connection stays active. Press **x** to show entries with different rule outcomes, and **Enter** to see both observed values. **r** reopens the second connection form for a fresh paired run. **e** writes a redacted comparison with an audit for each side and aliases for the rules whose outcomes differ. The export uses the labels `current` and `peer` for the two sides.

For automation, use `--verify-keys` with the same rules format. Each entry in the JSON array needs a UTF-8 `key` or a binary `hex` value, plus an `expect` object.

```json
[
  {"key":"jobs:active","expect":{"type":"hash","ttl":{"min_seconds":60,"max_seconds":7200}}},
  {"key":"flags:checkout","expect":{"ttl":"persistent","max_estimated_bytes":4096}},
  {"hex":"00ff","expect":{"exists":false}}
]
```

```bash
redis-tui-rust --profile prod-cache --password-env REDIS_PASSWORD \
  --verify-keys checks.json > verification.json
```

Type, TTL, and memory constraints require the Key to exist. TTL bounds are inclusive and can be supplied separately. The verifier reads `TYPE` for each Key and sends `TTL` or `MEMORY USAGE` only when the corresponding expectation is present. The memory limit compares against Redis's estimate. The JSON keeps report-local aliases and adds `verification` for each checked Key and for the whole run. [Redis TTL](https://redis.io/docs/latest/commands/ttl/) · [Redis MEMORY USAGE](https://redis.io/docs/latest/commands/memory-usage/)

| Exit code | Rollout result |
| --- | --- |
| 0 | Every expectation passed. |
| 1 | The input file, connection setup, or output failed. |
| 2 | At least one check could not be verified and no mismatch was confirmed. |
| 3 | At least one mismatch was confirmed, including when other checks are indeterminate. |

Pass the same manifest to `--inspect-keys` to read all metadata and evaluate the supplied expectations. That mode can return **2** for gaps in metadata outside the expectations.

Both commands reuse an authenticated connection for concurrent probes to the same destination and cache up to eight destinations for the run. If a shared connection drops, affected probes can reconnect once within their existing time limits. Redis Cluster `ASK` redirects use a dedicated connection because `ASKING` changes state on that socket. [Redis connection multiplexing](https://docs.rs/redis/latest/redis/aio/struct.MultiplexedConnection.html) · [Redis Cluster ASK redirection](https://redis.io/docs/latest/operate/oss_and_stack/reference/cluster-spec/#ask-redirection)

During cluster failover, concurrent lookups share a slot-map refresh. A usable map is applied to the remaining Keys in the same run. The cluster report's `routing` object counts refresh attempts, applied updates, and refreshes deferred briefly after a failure on the same route. Affected checks remain indeterminate while the route cannot be confirmed. [Redis Cluster redirection and routing](https://redis.io/docs/latest/operate/oss_and_stack/reference/cluster-spec/#client-connections-and-redirection-handling)

For Sentinel connections, both batch commands verify `ROLE` on the connection used for each Key read and compare the primary candidates from the configured Sentinels before writing the report. A primary switch or a lost read connection can trigger one replay of the entire batch within its original read budget. If confirmation fails, including when two candidates both report that they are primary, the report keeps all input aliases, marks their observations `primary_unconfirmed` and exits **2**. See `primary_verification.confirmed` and `primary_verification.replayed` in the report. [Redis Sentinel client specification](https://redis.io/docs/latest/develop/reference/sentinel-clients/)

### Cluster failover and ACL access

Single-key detail requests refresh the cluster map and retry once when an owner reports `MOVED` or its connection fails. During migration, an `ASK` response can route the detail request to a previously discovered primary. The client sends `ASKING` before the redirected reads and keeps the original slot map. A successful change to primary ownership clears cached scans and their growth baseline. Press **F5** before rerunning a scan after a failover. [Redis cluster routing](https://redis.io/docs/latest/operate/oss_and_stack/reference/cluster-spec/#redirection-and-resharding)

For Redis Cluster behind port forwarding, create a text file with one advertised address and its reachable address per line. Include replicas that may become primaries. Use `[IPv6]:port` for IPv6 addresses and `#` for comments.

```text
cache-01.internal:6379 127.0.0.1:16379
cache-02.internal:6379 127.0.0.1:16380
```

Set **集群映射文件** in the connection form or pass `--url redis://127.0.0.1:16379 --cluster-map /path/to/cluster.txt`. The seed URL uses the reachable address. The topology view lists each advertised address alongside its forwarding address and marks missing entries. Reads and redirects use the mapped nodes. For `rediss://`, certificates are checked against the advertised host by default. Use `--tls-name` when all nodes use a shared certificate name. The mapping file is selected per session and is read again on reconnect. [Redis slot endpoints](https://redis.io/docs/latest/commands/cluster-slots/)

Use a dedicated Redis ACL user whose permissions match the views you need. Cluster discovery and refresh use `CLUSTER SLOTS`. Standalone detection can use `INFO server`. Browsing uses `SCAN`, and ranking and comparison use `MEMORY USAGE`. Details use `TYPE`, `TTL`, `MEMORY USAGE` and the read command for each type (`GETRANGE`, `HSCAN`, `SSCAN`, `LRANGE`, `ZRANGE` or `XRANGE`). Cluster migration previews also use `ASKING`. Standalone DB switching uses `SELECT`. [Redis ACL reference](https://redis.io/docs/latest/operate/oss_and_stack/management/security/acl/#acl-rules)

Node monitoring needs `INFO` and the slow log needs `SLOWLOG GET`. You can leave those commands disabled for users who only need key browsing and memory sampling.

Stream group listings need `XINFO STREAM` and `XINFO GROUPS`. Entering a group name directly works with `XPENDING`, and message previews use `XRANGE`. These views do not deliver, claim, or acknowledge messages.

### Copy selected Keys between clusters

Save separate named connections for the source and target Redis Cluster. Put up to 200 exact Keys in a JSON array, using strings or objects such as `{"hex":"00ff"}` for binary Keys. Both clusters must have full slot coverage and distinct node identities. Each cluster connection uses DB 0.

```bash
# Preview eligible Keys, existing target Keys, and missing source Keys.
redis-tui-rust --profile staging --target-profile production --copy-keys keys.json

# Copy the eligible Keys and write a redacted per-Key report.
redis-tui-rust --profile staging --target-profile production --copy-keys keys.json \
  --password-env SOURCE_PASSWORD --target-password-env TARGET_PASSWORD \
  --apply-copy > copy-results.json
```

The copier checks the slot owner and the connected node's identity on each side. It uses `DUMP` and `PTTL` together on the source, then sends `RESTORE` with the remaining lifetime to the target. The source stays intact, and Redis protects existing target Keys at write time. The source ACL needs discovery, `CLUSTER MYID`, `MEMORY USAGE`, and, for an applied copy, `MULTI`, `EXEC`, `DUMP`, and `PTTL`. The target ACL needs discovery, `CLUSTER MYID`, `EXISTS`, and, for an applied copy, `RESTORE`. [Redis DUMP](https://redis.io/docs/latest/commands/dump/) · [Redis PTTL](https://redis.io/docs/latest/commands/pttl/) · [Redis RESTORE](https://redis.io/docs/latest/commands/restore/)

Each Key is capped at a 4 MiB memory estimate and a 4 MiB serialized payload. An applied run reports results per Key and can complete with gaps, for example when a slot changes ownership, the target rejects the payload, or a write response times out. Exit code **2** identifies incomplete batches. Repeat the same list after reviewing the report. The copier skips existing target Keys on each run.

### Plan a live migration

The Rust client runs a full sync followed by incremental replication between two Redis 7+ clusters in DB 0. To copy a short list into an existing database and skip name conflicts, use [selected key copy](#copy-selected-keys-between-clusters). Redis TUI starts a pinned RedisShake container and checks per-primary replication offsets and writer queues. Use an **empty, dedicated target** and keep applications connected to the source while sync runs. The source connection reads Redis metadata and the replication stream. RedisShake writes the target only. [RedisShake sync reader](https://tair-opensource.github.io/RedisShake/en/reader/sync_reader.html)

Both clusters must have all slots assigned, stable primary nodes and distinct advertised addresses. Use direct `redis://` endpoints on a trusted private network and a user-defined Docker network that reaches the advertised Redis addresses. The source ACL needs `PSYNC`, `REPLCONF` and the discovery and verification commands. The target ACL needs to apply the replicated commands and serve verification reads. For CLI authentication, use `--password-env` and `--target-password-env`. The client passes credentials over stdin to a temporary in-memory configuration inside the container. Use `--cluster-map` and `--target-cluster-map` when the Rust client needs different dial addresses from the engine.

Prepare the pinned RedisShake image on the machine running Redis TUI. Windows needs a Docker engine that runs Linux containers for this operation.

```bash
docker pull ghcr.io/tair-opensource/redisshake@sha256:72540833ee37c05c63d45f8ccb6122bc83f067442ea1e934d1793b6dedec4e2e
```

#### Migrate in the Rust TUI

1. Save each connection with **Shift+S** after connecting. Press **F10** from login, saved connections, big-key ranking or node status. Type a name or address to filter. Pick the source, then the target with the arrow keys and **Enter**.
2. Enter the private Docker network. **Tab** moves through the two masked passwords, optional address maps and time limit. **Enter** runs read-only preflight. Check the direction, endpoints and key counts. Type `MIGRATE` and press **Enter** to start. The client verifies cluster identity and target emptiness again.
3. Track completed source shards, keys on each side, replication backlog in bytes and unacknowledged commands. **Up/Down** selects a shard. A dash means the measurement is unavailable. Zero backlog alone does not authorize cutover.
4. At **等待停写**, pause writes outside Redis TUI and drain in-flight requests. Press **v**, type `WRITES FENCED` and press **Enter**. Keep the fence active until validation passes and you have switched traffic manually. The TUI needs no signal file.
5. Review counts, serialized values and expiry checks. **禁止切流** means keep traffic on the source. To abort a running migration, press **Esc**, type `STOP` and press **Enter**. This stops replication and leaves any copied data on the target.

#### Migrate from the CLI

Save two profiles named `source` and `target`. Replace `redis-migration` below with your existing private Docker network. The first Redis TUI command runs a read-only preflight. Only `--apply-migration` starts the container, confirms primary identities and an empty target from inside its network, then starts replication. The default deadline is 30 minutes. Override it with `--migration-seconds` (10–86400).

```bash
redis-tui-rust --profile source --target-profile target --migrate-cluster
redis-tui-rust --profile source --target-profile target --migrate-cluster \
  --apply-migration --migration-network redis-migration \
  --cutover-signal ./writes-fenced > migration-result.json
```

1. Watch `migration_phase`, `migration_lag_bytes`, and `pending_target_entries` on stderr. Source writes can continue through full sync and incremental catch-up. Enter the cutover window after `awaiting_write_fence`, or when the backlog is small enough for your application to drain after fencing.
2. Pause writes in your application or proxy and drain in-flight writes. The signal file only records your confirmation. Redis TUI cannot block writers for you. Keep new writes queued or retrying. In a second terminal, create the previously absent signal file after that fence is active.

   ```bash
   printf 'WRITES FENCED\n' > ./writes-fenced.tmp && mv ./writes-fenced.tmp ./writes-fenced
   ```

3. Keep the fence active through validation and the application cutover. Once the engine catches up to the fence, Redis TUI stops it and compares counts, serialized values and absolute expiry times. Switch the application endpoint after reviewing `ready_to_cut_over: true` and its redacted per-shard offsets. If the command exits nonzero, the report is missing, or validation is blocked, keep traffic on the source. Exit code **2** signals a blocked migration. The target may contain partial data. Inspect the report and use a fresh empty target if replication needs to restart.

#### Limits and rollback

The engine is limited to 2,000 commands per second per target primary. Verification supports up to 100,000 keys and 4 MiB per key for both estimated memory and serialized size, with a 1-second TTL tolerance. A change in replication offsets during verification (even a heartbeat), expiring keys or different serialization of equivalent values can block validation. Allow enough time for validation before scheduling the fence. Retain the source for rollback and reconcile writes made after the cutover before routing traffic back.

### Delete a Key

In the Rust client, open the key’s value view and press **x** or **Delete**. This removes the **whole key**, including all collection members or stream entries. Check the Key and node shown in the detail view. Type **DELETE** and press **Enter** to send one `UNLINK`. Press **Esc** to cancel. The current connection needs `UNLINK` and either `CLUSTER MYID` on Redis Cluster or `ROLE` on standalone Redis. If the response is lost, reopen the Key to check the result before retrying.

### Mutual TLS with client certificates

For a Redis deployment that requires a client certificate, enter the **客户端证书 PEM** and **客户端私钥 PEM** paths in the Rust connection form, or pass both options below. Use a PEM certificate chain and its matching unencrypted PEM private key. Run the client on a machine authorized to read those files. Saved Rust profiles store the paths, and Redis ACL credentials are still entered separately. [Redis TLS reference](https://redis.io/docs/latest/operate/oss_and_stack/management/security/encryption/)

```bash
redis-tui-rust --url rediss://cache.internal:6379 --ca-cert /path/to/ca.pem \
  --tls-client-cert /path/to/client-chain.pem --tls-client-key /path/to/client-key.pem \
  --user redis-reader --askpass
```

The same options work for Redis Cluster and through an SSH bastion. For a Sentinel endpoint that requires its own client certificate, add `client_cert` and `client_key` to the Sentinel JSON configuration. Relative paths resolve from that file. Redis data nodes continue to use the identity specified in the Redis connection form or CLI.

### Redis Sentinel

In the Rust client, set **Sentinel 配置文件** in the connection form or pass `--sentinel-config FILE`. This example describes three Sentinel endpoints for the same service. Specify an explicit port for each endpoint.

```json
{
  "service": "cache-primary",
  "endpoints": ["redis://sentinel-1:26379", "redis://sentinel-2:26379", "redis://sentinel-3:26379"],
  "username": "sentinel-reader"
}
```

The Sentinel service supplies the actual Redis host and port. Your Redis URL supplies the database and TLS mode. Use `--user NAME --askpass` for the Redis ACL and `--sentinel-askpass` for the Sentinel password. For headless snapshots, pass `--password-env VAR --sentinel-password-env VAR` with separate environment variables.

```bash
redis-tui-rust --url redis://127.0.0.1:6379/1 --user redis-reader --askpass \
  --sentinel-config sentinel.json --sentinel-askpass
```

The Sentinel ACL needs `SENTINEL GET-MASTER-ADDR-BY-NAME`. The Redis ACL needs `ROLE` plus the commands for the views you use. For Sentinel TLS, use `rediss://` on every Sentinel endpoint and set optional `ca_cert` and `tls_name` in the JSON. Relative CA paths resolve from that file. Configure data-side TLS separately with a `rediss://` Redis URL and the usual `--ca-cert` and `--tls-name` flags. The announced Redis endpoint must be reachable from the client. [Redis Sentinel client specification](https://redis.io/docs/latest/develop/reference/sentinel-clients/)

Press **F5** to check the primary immediately. Redis reads also resolve the primary through Sentinel. When its address changes, the client clears cached scans, pages, and growth baselines. Save connections with **S**. Sentinel profiles store the JSON path and Redis options in Rust's profile format and prompt for passwords again when opened.

### Connect through an SSH bastion

Use the **SSH Host** field in the Rust client or pass `--ssh-host` with a system OpenSSH host alias. Configure the SSH user, identity, or jump hosts in your usual OpenSSH config. For a separate config file, use **SSH 配置文件** or `--ssh-config FILE`. The SSH host key must already be trusted. Key-based and SSH agent authentication work in noninteractive mode. This option requires the system `ssh` command. [OpenSSH configuration](https://man.openbsd.org/ssh_config)

```bash
redis-tui-rust --ssh-host redis-bastion --url rediss://cache.internal:6379 \
  --user redis-reader --askpass --ca-cert /path/to/redis-ca.pem
```

Use Redis and Sentinel addresses reachable **from the bastion**, including any addresses in a cluster map. Each Redis connection opens an OpenSSH TCP forwarding channel to the selected endpoint. Redis ACL authentication and TLS certificate checks still apply inside the SSH channel. Named SSH profiles keep the host alias and configuration paths. Passwords are entered again at connection time.

### Contributor checks

The [Verify clients workflow](.github/workflows/verify.yml) runs on pull requests to `main`, pushes to `main`, and manual runs. Linux exercises the Rust, Bash, and PowerShell clients against disposable Redis and tests extracted Linux archives on x86-64 and ARM64. The macOS job verifies a fresh universal app and stores the test ZIP with its checksum. The Windows job runs the built Rust console and the checked-in PowerShell launcher using a loopback Redis protocol fixture. The Windows Rust package check also verifies that mutual TLS accepts the assigned client certificate and rejects a missing certificate or a server name mismatch. macOS test artifacts use a local signature. Public macOS distribution requires the Developer ID signing and notarization steps described above.

Run the relevant tests from the repository root. The Redis integration checks require Docker, Compose for the legacy clients, and Python 3.11+ with `pexpect` for the Rust terminal tests.

```bash
cargo build --locked --manifest-path rust-preview/Cargo.toml
python3 rust-preview/tests/cluster_failover_smoke.py rust-preview/target/debug/redis-tui-rust
python3 rust-preview/tests/cluster_failover_smoke.py rust-preview/target/debug/redis-tui-rust --mapped
python3 rust-preview/tests/diagnostics_smoke.py rust-preview/target/debug/redis-tui-rust
python3 rust-preview/tests/durability_smoke.py rust-preview/target/debug/redis-tui-rust
python3 rust-preview/tests/expiration_smoke.py rust-preview/target/debug/redis-tui-rust
python3 rust-preview/tests/incident_smoke.py rust-preview/target/debug/redis-tui-rust
python3 rust-preview/tests/key_audit_smoke.py rust-preview/target/debug/redis-tui-rust
python3 rust-preview/tests/key_connections_smoke.py rust-preview/target/debug/redis-tui-rust
python3 rust-preview/tests/sentinel_audit_smoke.py rust-preview/target/debug/redis-tui-rust
python3 rust-preview/tests/browse_smoke.py rust-preview/target/debug/redis-tui-rust
python3 rust-preview/tests/keyspace_smoke.py rust-preview/target/debug/redis-tui-rust
python3 rust-preview/tests/mtls_smoke.py rust-preview/target/debug/redis-tui-rust
python3 rust-preview/tests/profiles_smoke.py rust-preview/target/debug/redis-tui-rust
python3 rust-preview/tests/report_diff_smoke.py rust-preview/target/debug/redis-tui-rust
python3 rust-preview/tests/sentinel_smoke.py rust-preview/target/debug/redis-tui-rust
python3 rust-preview/tests/sentinel_smoke.py rust-preview/target/debug/redis-tui-rust --tls
python3 rust-preview/tests/stream_diagnostics_smoke.py rust-preview/target/debug/redis-tui-rust
python3 rust-preview/tests/text_preview_smoke.py rust-preview/target/debug/redis-tui-rust
python3 rust-preview/tests/ssh_smoke.py rust-preview/target/debug/redis-tui-rust
python3 rust-preview/tests/tls_smoke.py rust-preview/target/debug/redis-tui-rust
python3 rust-preview/tests/tls_smoke.py rust-preview/target/debug/redis-tui-rust --mapped-cluster
python3 tests/legacy_smoke.py
```

Verify a Linux archive with `python3 rust-preview/tests/linux_package.py /path/to/Redis-TUI-VERSION-linux-ARCH.tar.gz`. On macOS, use `python3 rust-preview/tests/macos_package.py /path/to/Redis-TUI-VERSION-macOS-universal.zip`. On Windows, make OpenSSL available on PATH, install the `pexpect` and `pywinpty` test dependencies, then run `python -B rust-preview/tests/windows_package.py path\to\Redis-TUI-VERSION-windows-x86_64.zip`. Run `python -B tests/legacy_smoke.py` to verify the PowerShell ZIP.

The [release guide](docs/releasing.md) covers tagged builds, checksums, macOS notarization, and GitHub Release drafts.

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

### Rust 客户端

**Windows 界面**　请在传统 CMD 或 Windows PowerShell 中运行 `redis-tui-rust.exe`。推荐窗口大小为 80 列 × 25 行或更大。蓝底白字标出选中行，中文字段按显示宽度对齐，右上角保留 **F10 迁移** 入口。窗口小于 64×20 时请放大窗口，运行中的迁移会继续。独立的 PowerShell 脚本仍使用原有菜单。

1. macOS 解压后双击 [Redis TUI.app](#macos-app)，Windows 双击 [redis-tui-rust.exe](#windows-executable)，Linux 在解压目录运行 [`./redis-tui-rust --connection-form`](#linux-executable)。输入 Redis 地址和凭据，或选择已保存的连接。
2. 在大 Key 排行按 **f** 设置前缀，按 **b** 浏览 Key，按 **D** 盘点 DB 或分片。浏览时按 **]** 继续扫描，按 **[** 回看最近一批，按 **t** 回到排行。
3. 按 **h** 打开节点状态，选择节点后按 **w** 查看[连接压力](#connection-pressure)。用 **Tab** 切换排行和详情，用 **r** 刷新并查看变化。
4. [按清单复制](#copy-selected-keys-between-clusters)保留源 Key，跳过目标同名 Key。[跨集群在线迁移](#plan-a-live-migration)要求两个 Redis 7+ 集群和独占空目标库。命令行先运行 `--migrate-cluster` 预检，加 `--apply-migration` 后通过 Docker 运行 RedisShake，源库可继续读写。
5. 全量同步和增量追平后，在应用侧暂停写入，等在途请求完成再为 CLI 创建内容为 `WRITES FENCED` 的信号文件。保持停写，核对数量、值和过期时间。仅在报告显示 `ready_to_cut_over: true` 后手动切流。工具保留源库，不会自动切流。
6. 在值详情按 **x** 或 **Delete**，输入 **DELETE** 并回车确认[删除整个 Key](#delete-a-key)，包括集合内的所有成员。按 **Esc** 取消。
7. Windows Server 双击闪退时，完整解压后运行 `Start-Redis-TUI.cmd` 查看错误码和系统版本。按 **Ctrl+C** 退出，或在排行页按 **q**。

### F10 跨集群在线迁移（Rust v1.37.0）

先按[迁移准备说明](#plan-a-live-migration)拉取指定的 RedisShake 镜像。在线迁移需要支持 Linux 容器的 Docker 环境。普通浏览和诊断不需要 Docker。

1. 连接集群后用 **Shift+S** 保存命名连接。在登录、命名连接、大 Key 排行或节点状态页按 **F10**，依次选源集群和独占空目标集群。
2. 填写私有 Docker 网络名，按 **Tab** 填写密码、可选映射文件和超时秒数。按 **Enter** 只读预检，核对方向后输入 `MIGRATE` 并回车。
3. 看已完成主分片、两端 Key 数、各分片复制积压字节和待确认命令数。`--` 表示暂无数据。显示「等待停写」后在应用侧暂停写入，等在途请求完成再按 **v**，输入 `WRITES FENCED` 并回车，界面模式无需信号文件。
4. 保持停写，核对数量、值和过期时间。看到「校验通过」后手动切流。「禁止切流」时继续使用源库。运行中按 **Esc** 并输入 `STOP` 可以中止，已写入目标的数据会保留。

### Bash 和 PowerShell

1. 在 Windows 解压 [PowerShell 版](./redis-tui-powershell.zip?raw=true)后双击 `redis-tui.cmd`。Linux、WSL 和 macOS 可运行上方 Bash 脚本。
2. 输入单机或集群节点、端口和凭据。主菜单 `4` 可切换已保存的连接。单机下按 `6` 切换 DB，切换后自动回到只读。
3. 按 `2` 查 Key，输入序号查看详情。集合用 `<`、`>` 翻页，Hash 按 `f` 筛选字段名。String 最多预览前 64 KiB，支持格式化完整的 JSON 对象和数组。
4. 按 `3` → `4` 查看大 Key 排行。按主节点和前缀采样后，用 `s` 查看采样范围和成功测量数。
5. 在仓库根目录运行 `docker compose -f compose.demo.yml run --rm --build powershell` 体验 PowerShell 版。

Bash 版使用 `redis-cli`。开启 TLS 或切换到非零 DB 时需要 Python 3，安装 Python 3 也可格式化 JSON 预览。PowerShell 版使用 PowerShell 和 .NET，无需安装 Python 或 `redis-cli`。

集成测试使用 Bash 5.2、PowerShell 7.4 和容器内的 Redis 7.4 单机及集群。Windows PowerShell 5.1 和 WSL 启动器待实机验证。
