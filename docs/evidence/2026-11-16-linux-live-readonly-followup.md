# 目标 Linux 服务只读复核 — 2026-11-16（America/New_York）

> 历史归档。下文保留当时的版本、命令与实测结果。当前目标见[最终设计](../FINAL_SYSTEM_DESIGN.md)，实现进度以[实现状态](../IMPLEMENTATION_STATUS.md)为准。

> 证据索引（2026-11-20）。只读市场接入与目标机水位，供公共流证据溯源。 下文的日期、SHA 和运行结果按原记录解释。[当前实施状态](../IMPLEMENTATION_STATUS.md)

本轮实际采集时间为 **2026-11-17 04:56:22.938768–04:56:29.829394 UTC**，即纽约 **2026-11-16 23:56:22–23:56:29 EST**。目标为用户已授权的 `ubuntu@13.114.88.41`。只读使用用户指定 SSH 身份及非交互 sudo 读取服务状态、文件身份、白名单配置能力和日志指标；未读取密钥内容、进程环境或环境凭据文件，未修改远端文件、部署、停止/启动服务、激活模型或请求订单/账户操作。

结论：**当前旧服务仍只提供真实公开市场观察，不能提供完整真实 QVI 决策、模型资格、自身执行学习或经济表现证据。** 本地新增修复与先前在 `/tmp` 暂存并仅运行 `--help` 的 Linux 包没有安装进当前服务。本轮结果不能代替新版本部署或验收。

## 发布与运行身份

| 项目 | 实际结果 |
| --- | --- |
| current（采集开始/结束相同） | `/opt/mm/releases/348aa9832d46a67e6ae26002c3bb736194e9a6985af752b3be38e161a98413ba` |
| manifest SHA-256 | `348aa9832d46a67e6ae26002c3bb736194e9a6985af752b3be38e161a98413ba` |
| manifest schema / source_commit | `mm-release-v1` / `7a101e15c1973b7cfc551a5e8b15c6f785415ed5` |
| manifest built_at / source_clean | `2026-11-16T04:43:19Z` / `true`（清单声明） |
| Cargo.lock SHA-256 | `0c3a11cf9d3a19576fee3b392e33ae873d6ab1bcf6faf7d29e04ee4cc5939d47` |
| current exchange-connectors SHA-256 | `f87f9dc52b81aea083c2e3b19cf5485e2fb8ba4146cc915eb8ce32f3d6508010` |
| current exchange-offline SHA-256 | `19ad6cefbbc92b0f20104fae6df15ef02b5e76fdd6b6ecbf76c547e751670b30` |
| 运行中 `/proc/143120/exe` SHA-256 | `f87f9dc52b81aea083c2e3b19cf5485e2fb8ba4146cc915eb8ce32f3d6508010`，与 current 二进制相同 |
| 系统 / glibc | Linux `7.0.0-1014-aws` x86_64 / glibc 2.39 |
| manifest model_release_sha256 | `null` |

`systemctl list-units --all 'mm-*'` 本轮仅列出 `mm-shadow@binance-BTCUSDC.service`，`active/running`，MainPID 143113（bash）、直接子进程 143120（exchange-connectors）。启动时间仍为 `2026-11-16 21:10:06 UTC`，NRestarts=8。该范围不证明系统上不存在其他命名的服务或进程。

没有重新验证完整 manifest 文件集合或二进制可复现构建。脚本投影中的 `production:null` 来自 `.get`，表示字段缺失或 null 未区分，不能当作显式 `production=false` 声明。

## ModelRelease 与当前状态

配置仅输出能力存在性：`private=false`，`execution_present=false`、`control_socket_present=false`、`model_release_file_present=false`、`inline_model_release_present=false`。没有输出配置正文或账户身份。

`status.json` 的采样字段：

| 字段 | 结果 |
| --- | --- |
| semantic / book_valid | `feeds_healthy` / `true` |
| sequence | 56431665 |
| public_age_ns | 8337702（约 8.34 ms） |
| model_version / continuous_model_hash / continuous_time | 全部 `null` |
| unknown_model_errors | `["model_missing"]` |
| supported_value_nodes / readiness_disposition | 全部 `null` |
| halt_reasons | `["public_ingress_overload", "reconciliation_required"]` |
| recovery_issues | `["reconciliation_required"]` |
| active_orders / pending_commands / unknown_commands | 全部 0（公开 Shadow 的本地状态） |
| deadman_armed | `false` |
| model_fault / model_unavailable | 全部 `null` |

`feeds_healthy` 只是采样时的公开行情状态，不能解释为模型可用或允许发送。旧版 `model_unavailable=null` 也不能推翻配置缺模型、`model_missing` 和模型身份/价值缺失这三组证据。本地零订单不是交易所账户核账。

## 资源样本与近期日志

| 项目 | 实测 |
| --- | ---: |
| 总 RAM | 1998577664 bytes |
| MemAvailable | 1516187648 bytes |
| Swap | 0 |
| 根分区总量 / 可用 | 61285326848 / 24565719040 bytes |
| 根分区使用率 | 60% |
| loadavg 1/5/15 分钟 | 1.26 / 1.00 / 0.98 |
| PID143120 RSS | 34760 KiB |
| PID143120 ps CPU | 56.4%（进程累计平均，不是区间 CPU 采样） |
| systemd MemoryCurrent / Peak | 697167872 / 1304911872 bytes |
| 随后 cgroup memory.current | 697421824 bytes |
| cgroup anon / file / kernel | 24145920 / 638451712 / 34734080 bytes |
| cgroup memory.max | `max` |

systemd 与 cgroup 读取不同时，差值不解释为错误；cgroup 大部分为文件页缓存，不能当作进程堆占用。没有执行编译或负载压测。

journal 查询上限为过去 12 小时、最多 300 条，实际返回 7 条。只保留预设错误标记和时间，不归档任意原文。采样包含旧启动时的 `ModelUnavailable` / `no ModelRelease configured` / `public read-only collection`，以及此前 `failed` 和 `restart counter` 标记。未获取失败正文，不能据此指定失败原因或声称发生了新故障。当前状态仍保留入站过载和待核账暂停标记；它们可能是锁存状态，不能仅凭标记断言本轮刚发生新的过载。

最新 runlog 的有界读取：`/var/lib/mm/binance-BTCUSDC/runlog/runlog-1794863421708-143120-000007.ndjson`，采样文件大小 433402 bytes，读取上限 524288 bytes，成功解析 1909 条。识别出的 7 类指标各 272 条：ingress_batch、ingress_lag、evidence_append、session_apply、wal_commit、receive_to_decode、receive_to_book。该读取未发现所识别的 QVI/Proposal 延迟记录；这只限定于本次有界样本，不是对所有历史日志的穷尽断言。

最后同窗统计（wall_ms=1794891372247；UTC 2026-11-17T04:56:12.247000+00:00）：

| 阶段 | count | p50 ns | p99 ns | p99.9 ns | max ns |
| --- | ---: | ---: | ---: | ---: | ---: |
| latency_ingress_lag | 1222 | 134217727 | 353155229 | 353155229 | 353155229 |
| latency_evidence_append | 1222 | 16383 | 8388607 | 33554431 | 35455972 |
| latency_session_apply | 1222 | 1048575 | 16777215 | 43120056 | 43120056 |
| latency_wal_commit | 6256 | 511 | 8388607 | 16777215 | 38145787 |
| latency_receive_to_decode | 236 | 1048575 | 33554431 | 38659640 | 38659640 |
| latency_receive_to_book | 236 | 2097151 | 33554431 | 39985113 | 39985113 |

该窗 ingress_batch 为 237 batches、1222 records、最大 batch 272、330 core fsyncs、332 evidence fsyncs。保留的此前一个窗口 ingress_lag 最大值为 840594049 ns；最后窗口为 353155229 ns。不能把这些独立阶段的分位数相加，不能把公开观察延迟声称为完整决策或新代码性能。

## 精确执行与失败记录

开始时普通 sandbox 的下述最小只读命令以 exit 255 返回 `Operation not permitted`：

```sh
ssh -i /Users/jackyzhang/Desktop/LightsailDefaultKey-ap-northeast-1.pem -o BatchMode=yes -o StrictHostKeyChecking=yes -o ConnectTimeout=10 ubuntu@13.114.88.41 'date -u +%Y-%m-%dT%H:%M:%SZ'
```

同命令经已授权网络权限执行后未取得时间输出，最终 exit 255：`Connection closed by 13.114.88.41 port 22`。未将该失败当作主机状态证据。

成功采集命令（exit 0），其中 SSH 使用既有主机校验记录，脚本通过 stdin 执行；没有上传远端脚本文件：

```sh
ssh -i /Users/jackyzhang/Desktop/LightsailDefaultKey-ap-northeast-1.pem -o BatchMode=yes -o StrictHostKeyChecking=yes -o ConnectTimeout=10 -o ConnectionAttempts=1 -o ServerAliveInterval=10 -o ServerAliveCountMax=2 -T ubuntu@13.114.88.41 'sudo -n python3 -' < /private/tmp/mm-live-audit-20261117.py > /private/tmp/mm-live-audit-20261117.jsonl
```

只读脚本内的每个子命令 argv、退出状态及投影结果完整保存在下方。文件仅通过只读 open/read_text 读取；未读取任何 `.env`、`/proc/*/environ` 或密钥内容，没有执行远端交易二进制。标准 SSH/sudo 系统审计记录不等于部署或服务修改。

采集脚本 SHA-256：`b3f31c89d7c9e0e8e9104005e6f037774d9f16afd61b5aeee799f16a48917db1`。

采集结果 SHA-256：`0f1165fc51da69e105ddc0dbc2a6205f18a7e40562f52ec077d5e86777dbc2f9`。

## 采集脚本全文

```python
import datetime, hashlib, json, os, pathlib, subprocess, collections

def emit(kind, value):
    print(json.dumps({"kind": kind, "value": value}, sort_keys=True), flush=True)

def run(args):
    result = subprocess.run(args, text=True, capture_output=True, timeout=20)
    emit("command", {"argv": args, "exit": result.returncode})
    if result.returncode:
        emit("command_failure", {"argv": args, "stderr": result.stderr[:300]})
    return result.stdout

def sha(path):
    digest = hashlib.sha256()
    with open(path, "rb") as source:
        for block in iter(lambda: source.read(1024 * 1024), b""):
            digest.update(block)
    return digest.hexdigest()

def project_json(path, fields):
    p = pathlib.Path(path)
    if not p.exists():
        emit("missing", str(p))
        return
    if p.stat().st_size > 4 * 1024 * 1024:
        emit("bounded_read_refused", str(p))
        return
    value = json.loads(p.read_text())
    emit("json_projection", {"path": str(p), "mtime_ns": p.stat().st_mtime_ns,
                             "fields": {key: value.get(key) for key in fields}})

emit("start_utc", datetime.datetime.now(datetime.timezone.utc).isoformat())
emit("host", run(["uname", "-srmo"]).strip())
emit("glibc", run(["getconf", "GNU_LIBC_VERSION"]).strip())
emit("memory", run(["free", "-b"]).strip())
emit("disk", run(["df", "-B1", "/"]).strip())
emit("loadavg", pathlib.Path("/proc/loadavg").read_text().strip())
current = os.path.realpath("/opt/mm/current")
emit("current_start", current)
project_json(current + "/manifest.json", ["schema", "source_commit", "source_clean", "built_at",
    "cargo_lock_sha256", "model_release_sha256", "target_triple", "production"])
for name in ["manifest.json", "bin/exchange-connectors", "bin/exchange-offline"]:
    p = current + "/" + name
    if os.path.isfile(p):
        emit("file_identity", {"path": p, "bytes": os.path.getsize(p), "sha256": sha(p)})
units_text = run(["systemctl", "list-units", "--all", "mm-*", "--no-legend", "--plain", "--no-pager"])
emit("service_inventory", units_text.strip())
units = [line.split()[0] for line in units_text.splitlines() if line.strip().startswith("mm-")]
for unit in units:
    properties = ["Id", "ActiveState", "SubState", "MainPID", "NRestarts", "ActiveEnterTimestamp",
                  "MemoryCurrent", "MemoryPeak", "CPUUsageNSec", "ControlGroup"]
    lines = run(["systemctl", "show", unit, "--no-pager"] + ["--property=" + k for k in properties])
    props = dict(line.split("=", 1) for line in lines.splitlines() if "=" in line)
    emit("service", props)
    pid = int(props.get("MainPID", "0"))
    if pid:
        children_path = pathlib.Path(f"/proc/{pid}/task/{pid}/children")
        pids = [pid] + ([int(x) for x in children_path.read_text().split()] if children_path.exists() else [])
        emit("process_resources", run(["ps", "-p", ",".join(map(str, pids)), "-o", "pid,ppid,comm,pcpu,pmem,rss,etime"]).strip())
        for child in pids:
            exe = f"/proc/{child}/exe"
            try:
                emit("running_executable", {"pid": child, "path": os.readlink(exe), "sha256": sha(exe)})
            except (FileNotFoundError, PermissionError) as exc:
                emit("process_read_unavailable", {"pid": child, "exception": type(exc).__name__})
    cgroup = props.get("ControlGroup")
    if cgroup:
        for item in ["memory.current", "memory.peak", "memory.max", "memory.stat", "cpu.stat"]:
            p = pathlib.Path("/sys/fs/cgroup" + cgroup + "/" + item)
            if p.exists():
                data = p.read_text()
                if item == "memory.stat":
                    data = "\n".join(x for x in data.splitlines() if x.split()[0] in ["anon", "file", "kernel", "sock"])
                emit("cgroup", {"path": str(p), "data": data.strip()})
    journal = run(["journalctl", "-u", unit, "--since", "12 hours ago", "-n", "300", "--no-pager", "-o", "json"])
    markers = ["ModelUnavailable", "no ModelRelease configured", "public read-only collection",
               "public_ingress_overload", "reconciliation_required", "panic", "panicked", "error", "failed", "restart counter"]
    selected = []
    for line in journal.splitlines():
        try:
            row = json.loads(line)
            message = row.get("MESSAGE", "")
            if not isinstance(message, str):
                continue
            matched = [m for m in markers if m.lower() in message.lower()]
            if matched:
                selected.append({"realtime_us": row.get("__REALTIME_TIMESTAMP"), "markers": matched})
        except ValueError:
            continue
    emit("journal_markers_only", {"unit": unit, "examined_lines": len(journal.splitlines()), "matches": selected[-40:]})
    if unit.startswith("mm-shadow@") and unit.endswith(".service"):
        instance = unit[len("mm-shadow@"): -len(".service")]
        root = pathlib.Path("/var/lib/mm") / instance
        project_json(root / "status.json", ["sequence", "clock_ns", "semantic", "snapshot_ns",
            "model_version", "model_fault", "model_unavailable", "unknown_model_errors", "continuous_model_hash",
            "continuous_time", "supported_value_nodes", "readiness_disposition", "active_orders", "pending_commands",
            "unknown_commands", "book_valid", "public_age_ns", "halt_reasons", "recovery_issues", "deadman_armed"])
        config_path = root / "config.json"
        if config_path.exists() and config_path.stat().st_size <= 4 * 1024 * 1024:
            config = json.loads(config_path.read_text())
            emit("config_capability_presence_only", {"path": str(config_path), "private": config.get("private"),
                "execution_present": config.get("execution") is not None,
                "control_socket_present": config.get("control_socket") is not None,
                "model_release_file_present": config.get("model_release_file") is not None,
                "inline_model_release_present": config.get("model_release") is not None})
        logs = sorted((root / "runlog").glob("*.ndjson"), key=lambda p: p.stat().st_mtime_ns)
        if logs:
            log = logs[-1]
            size = log.stat().st_size
            with log.open("rb") as source:
                source.seek(max(0, size - 512 * 1024))
                lines = source.read(512 * 1024).splitlines()
            counts = collections.Counter()
            windows = []
            parsed = 0
            for line in lines:
                try:
                    row = json.loads(line)
                    parsed += 1
                    reason = row.get("reason", "")
                    if isinstance(reason, str) and (reason.startswith("latency_") or reason in ["ingress_batch", "halt_public_ingress_overload", "gate_blocked_model_unavailable", "action_model_unavailable"]):
                        counts[reason] += 1
                        values = row.get("values", {})
                        windows.append({"wall_ms": row.get("wall_ms"), "reason": reason,
                            "values": {k: v for k, v in values.items() if isinstance(v, (int, float))}})
                except (ValueError, AttributeError):
                    continue
            emit("bounded_runlog", {"path": str(log), "file_bytes": size, "read_limit": 512 * 1024,
                "parsed_records": parsed, "recognized_reason_counts": dict(counts), "last_numeric_records": windows[-30:]})
emit("current_end", os.path.realpath("/opt/mm/current"))
emit("end_utc", datetime.datetime.now(datetime.timezone.utc).isoformat())
```

## 白名单原始输出

```jsonl
{"kind": "start_utc", "value": "2026-11-17T04:56:22.938768+00:00"}
{"kind": "command", "value": {"argv": ["uname", "-srmo"], "exit": 0}}
{"kind": "host", "value": "Linux 7.0.0-1014-aws x86_64 GNU/Linux"}
{"kind": "command", "value": {"argv": ["getconf", "GNU_LIBC_VERSION"], "exit": 0}}
{"kind": "glibc", "value": "glibc 2.39"}
{"kind": "command", "value": {"argv": ["free", "-b"], "exit": 0}}
{"kind": "memory", "value": "total        used        free      shared  buff/cache   available\nMem:      1998577664   482390016   142229504     2871296  1592512512  1516187648\nSwap:              0           0           0"}
{"kind": "command", "value": {"argv": ["df", "-B1", "/"], "exit": 0}}
{"kind": "disk", "value": "Filesystem       1B-blocks        Used   Available Use% Mounted on\n/dev/root      61285326848 36702830592 24565719040  60% /"}
{"kind": "loadavg", "value": "1.26 1.00 0.98 1/173 145979"}
{"kind": "current_start", "value": "/opt/mm/releases/348aa9832d46a67e6ae26002c3bb736194e9a6985af752b3be38e161a98413ba"}
{"kind": "json_projection", "value": {"fields": {"built_at": "2026-11-16T04:43:19Z", "cargo_lock_sha256": "0c3a11cf9d3a19576fee3b392e33ae873d6ab1bcf6faf7d29e04ee4cc5939d47", "model_release_sha256": null, "production": null, "schema": "mm-release-v1", "source_clean": true, "source_commit": "7a101e15c1973b7cfc551a5e8b15c6f785415ed5", "target_triple": "x86_64-unknown-linux-gnu.2.39"}, "mtime_ns": 1794804199000000000, "path": "/opt/mm/releases/348aa9832d46a67e6ae26002c3bb736194e9a6985af752b3be38e161a98413ba/manifest.json"}}
{"kind": "file_identity", "value": {"bytes": 2379, "path": "/opt/mm/releases/348aa9832d46a67e6ae26002c3bb736194e9a6985af752b3be38e161a98413ba/manifest.json", "sha256": "348aa9832d46a67e6ae26002c3bb736194e9a6985af752b3be38e161a98413ba"}}
{"kind": "file_identity", "value": {"bytes": 64845520, "path": "/opt/mm/releases/348aa9832d46a67e6ae26002c3bb736194e9a6985af752b3be38e161a98413ba/bin/exchange-connectors", "sha256": "f87f9dc52b81aea083c2e3b19cf5485e2fb8ba4146cc915eb8ce32f3d6508010"}}
{"kind": "file_identity", "value": {"bytes": 77248152, "path": "/opt/mm/releases/348aa9832d46a67e6ae26002c3bb736194e9a6985af752b3be38e161a98413ba/bin/exchange-offline", "sha256": "19ad6cefbbc92b0f20104fae6df15ef02b5e76fdd6b6ecbf76c547e751670b30"}}
{"kind": "command", "value": {"argv": ["systemctl", "list-units", "--all", "mm-*", "--no-legend", "--plain", "--no-pager"], "exit": 0}}
{"kind": "service_inventory", "value": "mm-shadow@binance-BTCUSDC.service loaded active running Shadow Run binance-BTCUSDC (public data, no account, no orders)"}
{"kind": "command", "value": {"argv": ["systemctl", "show", "mm-shadow@binance-BTCUSDC.service", "--no-pager", "--property=Id", "--property=ActiveState", "--property=SubState", "--property=MainPID", "--property=NRestarts", "--property=ActiveEnterTimestamp", "--property=MemoryCurrent", "--property=MemoryPeak", "--property=CPUUsageNSec", "--property=ControlGroup"], "exit": 0}}
{"kind": "service", "value": {"ActiveEnterTimestamp": "Mon 2026-11-16 21:10:06 UTC", "ActiveState": "active", "CPUUsageNSec": "15806095627000", "ControlGroup": "/system.slice/system-mm\\x2dshadow.slice/mm-shadow@binance-BTCUSDC.service", "Id": "mm-shadow@binance-BTCUSDC.service", "MainPID": "143113", "MemoryCurrent": "697167872", "MemoryPeak": "1304911872", "NRestarts": "8", "SubState": "running"}}
{"kind": "command", "value": {"argv": ["ps", "-p", "143113,143120", "-o", "pid,ppid,comm,pcpu,pmem,rss,etime"], "exit": 0}}
{"kind": "process_resources", "value": "PID    PPID COMMAND         %CPU %MEM   RSS     ELAPSED\n 143113       1 bash             0.0  0.1  3708    07:46:21\n 143120  143113 exchange-connec 56.4  1.7 34760    07:46:21"}
{"kind": "running_executable", "value": {"path": "/usr/bin/bash", "pid": 143113, "sha256": "bc5945feb8bd26203ebfafea5ce1878bb2e32cb8fb50ab7ae395cfb1e1aaaef1"}}
{"kind": "running_executable", "value": {"path": "/opt/mm/releases/348aa9832d46a67e6ae26002c3bb736194e9a6985af752b3be38e161a98413ba/bin/exchange-connectors", "pid": 143120, "sha256": "f87f9dc52b81aea083c2e3b19cf5485e2fb8ba4146cc915eb8ce32f3d6508010"}}
{"kind": "cgroup", "value": {"data": "697421824", "path": "/sys/fs/cgroup/system.slice/system-mm\\x2dshadow.slice/mm-shadow@binance-BTCUSDC.service/memory.current"}}
{"kind": "cgroup", "value": {"data": "1304911872", "path": "/sys/fs/cgroup/system.slice/system-mm\\x2dshadow.slice/mm-shadow@binance-BTCUSDC.service/memory.peak"}}
{"kind": "cgroup", "value": {"data": "max", "path": "/sys/fs/cgroup/system.slice/system-mm\\x2dshadow.slice/mm-shadow@binance-BTCUSDC.service/memory.max"}}
{"kind": "cgroup", "value": {"data": "anon 24145920\nfile 638451712\nkernel 34734080\nsock 4096", "path": "/sys/fs/cgroup/system.slice/system-mm\\x2dshadow.slice/mm-shadow@binance-BTCUSDC.service/memory.stat"}}
{"kind": "cgroup", "value": {"data": "usage_usec 15806673554\nuser_usec 15187500269\nsystem_usec 619173285\nnice_usec 0\ncore_sched.force_idle_usec 0", "path": "/sys/fs/cgroup/system.slice/system-mm\\x2dshadow.slice/mm-shadow@binance-BTCUSDC.service/cpu.stat"}}
{"kind": "command", "value": {"argv": ["journalctl", "-u", "mm-shadow@binance-BTCUSDC.service", "--since", "12 hours ago", "-n", "300", "--no-pager", "-o", "json"], "exit": 0}}
{"kind": "journal_markers_only", "value": {"examined_lines": 7, "matches": [{"markers": ["failed"], "realtime_us": "1794862806460463"}, {"markers": ["restart counter"], "realtime_us": "1794863406599758"}, {"markers": ["ModelUnavailable", "no ModelRelease configured", "public read-only collection"], "realtime_us": "1794863421710999"}], "unit": "mm-shadow@binance-BTCUSDC.service"}}
{"kind": "json_projection", "value": {"fields": {"active_orders": 0, "book_valid": true, "clock_ns": 84465242298434, "continuous_model_hash": null, "continuous_time": null, "deadman_armed": false, "halt_reasons": ["public_ingress_overload", "reconciliation_required"], "model_fault": null, "model_unavailable": null, "model_version": null, "pending_commands": 0, "public_age_ns": 8337702, "readiness_disposition": null, "recovery_issues": ["reconciliation_required"], "semantic": "feeds_healthy", "sequence": 56431665, "snapshot_ns": 84465242298434, "supported_value_nodes": null, "unknown_commands": 0, "unknown_model_errors": ["model_missing"]}, "mtime_ns": 1794891380158771374, "path": "/var/lib/mm/binance-BTCUSDC/status.json"}}
{"kind": "config_capability_presence_only", "value": {"control_socket_present": false, "execution_present": false, "inline_model_release_present": false, "model_release_file_present": false, "path": "/var/lib/mm/binance-BTCUSDC/config.json", "private": false}}
{"kind": "bounded_runlog", "value": {"file_bytes": 433402, "last_numeric_records": [{"reason": "latency_receive_to_book", "values": {"count": 267, "max_ns": 33565155, "p50_ns": 2097151, "p999_ns": 33565155, "p99_ns": 33554431, "sum_ns": 1226017895}, "wall_ms": 1794891332168}, {"reason": "ingress_batch", "values": {"batches": 267, "core_fsyncs": 416, "evidence_fsyncs": 420, "max": 690, "records": 2042}, "wall_ms": 1794891332168}, {"reason": "latency_ingress_lag", "values": {"count": 1026, "max_ns": 246312390, "p50_ns": 33554431, "p999_ns": 246312390, "p99_ns": 246312390, "sum_ns": 67035207172}, "wall_ms": 1794891342168}, {"reason": "latency_evidence_append", "values": {"count": 1026, "max_ns": 23587325, "p50_ns": 16383, "p999_ns": 16777215, "p99_ns": 4194303, "sum_ns": 252689795}, "wall_ms": 1794891342168}, {"reason": "latency_session_apply", "values": {"count": 1026, "max_ns": 40907450, "p50_ns": 524287, "p999_ns": 40907450, "p99_ns": 33554431, "sum_ns": 1405175844}, "wall_ms": 1794891342168}, {"reason": "latency_wal_commit", "values": {"count": 6801, "max_ns": 43093053, "p50_ns": 511, "p999_ns": 16777215, "p99_ns": 8388607, "sum_ns": 1579889930}, "wall_ms": 1794891342168}, {"reason": "latency_receive_to_decode", "values": {"count": 227, "max_ns": 38186469, "p50_ns": 1048575, "p999_ns": 38186469, "p99_ns": 38186469, "sum_ns": 847267769}, "wall_ms": 1794891342168}, {"reason": "latency_receive_to_book", "values": {"count": 227, "max_ns": 40963593, "p50_ns": 2097151, "p999_ns": 40963593, "p99_ns": 40963593, "sum_ns": 1069806643}, "wall_ms": 1794891342168}, {"reason": "ingress_batch", "values": {"batches": 228, "core_fsyncs": 289, "evidence_fsyncs": 292, "max": 190, "records": 1026}, "wall_ms": 1794891342168}, {"reason": "latency_ingress_lag", "values": {"count": 1427, "max_ns": 840594049, "p50_ns": 268435455, "p999_ns": 840594049, "p99_ns": 840594049, "sum_ns": 366696667038}, "wall_ms": 1794891352168}, {"reason": "latency_evidence_append", "values": {"count": 1427, "max_ns": 44704214, "p50_ns": 16383, "p999_ns": 33554431, "p99_ns": 4194303, "sum_ns": 474181001}, "wall_ms": 1794891352168}, {"reason": "latency_session_apply", "values": {"count": 1427, "max_ns": 40473057, "p50_ns": 524287, "p999_ns": 40473057, "p99_ns": 33554431, "sum_ns": 1878103111}, "wall_ms": 1794891352168}, {"reason": "latency_wal_commit", "values": {"count": 6247, "max_ns": 43486556, "p50_ns": 511, "p999_ns": 33554431, "p99_ns": 8388607, "sum_ns": 1780284140}, "wall_ms": 1794891352168}, {"reason": "latency_receive_to_decode", "values": {"count": 259, "max_ns": 34487774, "p50_ns": 1048575, "p999_ns": 34487774, "p99_ns": 33554431, "sum_ns": 750113495}, "wall_ms": 1794891352168}, {"reason": "latency_receive_to_book", "values": {"count": 259, "max_ns": 35039293, "p50_ns": 2097151, "p999_ns": 35039293, "p99_ns": 35039293, "sum_ns": 972334405}, "wall_ms": 1794891352168}, {"reason": "ingress_batch", "values": {"batches": 259, "core_fsyncs": 359, "evidence_fsyncs": 365, "max": 732, "records": 1427}, "wall_ms": 1794891352168}, {"reason": "latency_ingress_lag", "values": {"count": 1101, "max_ns": 195608915, "p50_ns": 67108863, "p999_ns": 195608915, "p99_ns": 195608915, "sum_ns": 59552934569}, "wall_ms": 1794891362247}, {"reason": "latency_evidence_append", "values": {"count": 1101, "max_ns": 37688361, "p50_ns": 16383, "p999_ns": 37688361, "p99_ns": 4194303, "sum_ns": 406172271}, "wall_ms": 1794891362247}, {"reason": "latency_session_apply", "values": {"count": 1101, "max_ns": 34623517, "p50_ns": 524287, "p999_ns": 33554431, "p99_ns": 33554431, "sum_ns": 1270698569}, "wall_ms": 1794891362247}, {"reason": "latency_wal_commit", "values": {"count": 6634, "max_ns": 63021469, "p50_ns": 511, "p999_ns": 63021469, "p99_ns": 8388607, "sum_ns": 1803953147}, "wall_ms": 1794891362247}, {"reason": "latency_receive_to_decode", "values": {"count": 224, "max_ns": 39737665, "p50_ns": 1048575, "p999_ns": 39737665, "p99_ns": 39737665, "sum_ns": 691917878}, "wall_ms": 1794891362247}, {"reason": "latency_receive_to_book", "values": {"count": 224, "max_ns": 40202163, "p50_ns": 2097151, "p999_ns": 40202163, "p99_ns": 40202163, "sum_ns": 939198887}, "wall_ms": 1794891362247}, {"reason": "ingress_batch", "values": {"batches": 224, "core_fsyncs": 290, "evidence_fsyncs": 291, "max": 204, "records": 1101}, "wall_ms": 1794891362247}, {"reason": "latency_ingress_lag", "values": {"count": 1222, "max_ns": 353155229, "p50_ns": 134217727, "p999_ns": 353155229, "p99_ns": 353155229, "sum_ns": 118861704320}, "wall_ms": 1794891372247}, {"reason": "latency_evidence_append", "values": {"count": 1222, "max_ns": 35455972, "p50_ns": 16383, "p999_ns": 33554431, "p99_ns": 8388607, "sum_ns": 445874724}, "wall_ms": 1794891372247}, {"reason": "latency_session_apply", "values": {"count": 1222, "max_ns": 43120056, "p50_ns": 1048575, "p999_ns": 43120056, "p99_ns": 16777215, "sum_ns": 1570603880}, "wall_ms": 1794891372247}, {"reason": "latency_wal_commit", "values": {"count": 6256, "max_ns": 38145787, "p50_ns": 511, "p999_ns": 16777215, "p99_ns": 8388607, "sum_ns": 1666072185}, "wall_ms": 1794891372247}, {"reason": "latency_receive_to_decode", "values": {"count": 236, "max_ns": 38659640, "p50_ns": 1048575, "p999_ns": 38659640, "p99_ns": 33554431, "sum_ns": 809941545}, "wall_ms": 1794891372247}, {"reason": "latency_receive_to_book", "values": {"count": 236, "max_ns": 39985113, "p50_ns": 2097151, "p999_ns": 39985113, "p99_ns": 33554431, "sum_ns": 1041958834}, "wall_ms": 1794891372247}, {"reason": "ingress_batch", "values": {"batches": 237, "core_fsyncs": 330, "evidence_fsyncs": 332, "max": 272, "records": 1222}, "wall_ms": 1794891372247}], "parsed_records": 1909, "path": "/var/lib/mm/binance-BTCUSDC/runlog/runlog-1794863421708-143120-000007.ndjson", "read_limit": 524288, "recognized_reason_counts": {"ingress_batch": 272, "latency_evidence_append": 272, "latency_ingress_lag": 272, "latency_receive_to_book": 272, "latency_receive_to_decode": 272, "latency_session_apply": 272, "latency_wal_commit": 272}}}
{"kind": "current_end", "value": "/opt/mm/releases/348aa9832d46a67e6ae26002c3bb736194e9a6985af752b3be38e161a98413ba"}
{"kind": "end_utc", "value": "2026-11-17T04:56:29.829394+00:00"}
```

## 未验证项

本轮未部署本地代码或暂存 Linux 包，未安装/激活 ModelRelease，未验证新价值函数、连续后验域、动作覆盖、路径风险和终端退出，未读取或核账真实账户，未验证实际下单、独立保护接管或收益。此前 State15 checkpoint 与新 schema 的迁移问题未在本轮重做。证据只证明上述时点的旧公开观察服务和资源状态。
