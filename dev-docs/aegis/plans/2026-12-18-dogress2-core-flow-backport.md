# dogress2 核心流程改进回灌（A1–A8）

- **日期**：2026-12-18
- **基线**：hydra `main` @ `b43856d`；参考 dogress2 `main` @ `d3e84e9` + 未提交工作树
- **状态**：已实现、已通过本地单元/集成/关键 e2e；待提交
- **方法**：4 路独立分析子 agent → @oracle 证据审计 → 3 份技术方案 → @oracle 计划评审（`PLAN GATE: PASS`，winner = contract-fidelity 方案 + amendments）

## 1. 证据筛选（只保留有证据且适用 Hydra 的改进）

| ID | 改进 | 证据 | 结论 |
|---|---|---|---|
| A1 | SSE usage：Anthropic total input（cache read + creation）、line-start `data:`、多行 event、brace-completion tail、内容 decoy | dogress2 动态 probe（10/100/50 → 160；pretty/newline/decoy）；committed core SSE 48/48；Wave-2 独立复审 | 实施 |
| A2 | admission resize CAS + unlimited/删除 provider 清理 | dogress2 M1 动态复现 `permits=3 cap=2` 5/12；CAS 后 64 并发测试；独立复审 | 实施 |
| A3 | upstream path traversal 校验 | dogress2 P0-5 单元矩阵 + raw-socket e2e（400 / 0 upstream）；审计实证 | 实施 |
| A4 | process-unique trace id | dogress2 8×1000 唯一性测试；Hydra 旧实现只用 `tid.len()`，且 trace id 是 ClickHouse/GreptimeDB dedup 依据 | 实施 |
| A5 | breaker admin：force_revive / prune / gauge lowering | dogress2 两次生产事件（reset no-op、gauge 卡 1）+ 测试 | 实施 |
| A6 | probe timeout 不得 TCP 复活；TCP fallback 有界 | dogress2 d65f85e 测试；Hydra 同代码形状 | 实施 |
| A7 | breaker host / `(provider, model)` 作用域 | dogress2 57c618d 5 条 e2e + 计划 G0–G6（混合版本/基数/回滚） | 实施（本地 pair 状态） |
| A8 | 413 close-without-drain | dogress2 L22 Wave-4 测试；Hydra 413 仍无界 drain | 实施 |

**未采纳/延后**：dogress2 的 magic key/external auth/sub-tenant/leaderless commit/etcd/静态 membership（架构不兼容）、uncommitted provider-model-hidden（无 committed 证据）、32 MiB SSE tail（Hydra 保持 64 KiB）、M23 Redis bucket、runtime timeout API、全局 body budget（未压测）、H7 provider limit（Hydra 明确拒绝配置）、UI pair table/CLI（非本轮必需）。

## 2. 实现（按 contract-fidelity 方案，含 oracle amendments）

### A1 SSE
- `crates/hydra-core/src/sse.rs`：line-start `data:` / 多行 event / 完整 `[DONE]` / brace-completion tail；保留 Hydra 64 KiB cap、multi-object absorb、OpenAI last-wins-`Some`、跨 schema 字段 fallback；Anthropic 新增 `cache_creation_input_tokens`，`tokens_in = input + cache_read + cache_creation`，`cache_hit = cache_read`。
- `crates/hydra-core/tests/sse.rs`：新增 H8、pretty multi-line、split-at-newline、decoy、component-omission 等测试；更新旧 Anthropic 期望值（42+7 → 49；120+77 → 197）。
- 文档：`model.rs`、`design.md`、`README*.md`、`environment/clickhouse/init.sql` 同步 total-input 语义。

### A2 admission
- `proxy/admission.rs`：`resize_to` 改 CAS loop，只返回已安装/匹配 generation；`max_concurrency==0` 删除旧 gate；新增 `prune_to`。
- `boot/mod.rs`：一个 `ConfigStore::on_snapshot_change` hook 同时 prune breaker + admission（本地写/peer reload 均覆盖）。
- `tests/admission.rs`：64 并发 barrier resize 10 轮、unlimited 清理、prune 后 held permit drain。

### A3 path
- `hydra-core/src/rewrite.rs`：`PathReject` / `validate_path`；`rewrite_path -> Result`；保留 `authority_host()` IPv6 行为。
- `provider_client.rs`：`build_request -> Result`，parsed endpoint 与 malformed-endpoint fallback 都校验。
- `proxy.rs`：认证后、读 body/admission 前校验，400 `path_traversal` / `malformed_path` + close；failover loop 防御性处理。
- 测试：core matrix；provider_client unit；`terminate_mode::path_traversal_is_rejected_before_the_upstream`（raw socket，0 upstream）。

### A4 trace id
- 新增 `crates/hydra-server/src/trace_id.rs`：pid + boot nanos prefix + `AtomicU64` sequence；替换 `proxy::new_trace_id` 调用点。
- 测试：8×1000 唯一性 + grammar；admin relayed-id 兼容。

### A5/A6/A7 breaker
- `hydra-core/src/breaker.rs`：`DeadTier{Host,Pair}` + `BreakerView::dead_tier(provider, model)`；`Breaker` 保持 host-only 测试 double。
- `proxy/breaker_wrap.rs`：host/pair 独立 dead set + 连续计数；host 仅 connect 类失败；pair 5xx / first-byte / stream-idle / 非 connect transport；4xx/408/429/passthrough 不记账；real success 清 pair+host，probe success 清 host+全部 pair；`force_revive` 清 local+cluster+pair+计数并撤回本节点票；`prune_to` 清理 provider/model 并归零 gauge；`hydra_breaker_pair_dead{provider,model}`；`HYDRA_BREAKER_SCOPE=provider` 回滚。
- `proxy.rs`：按 `is_connect` / pair 分支归因；preserve connect-only failover double-billing rule；model-less passthrough 不记账。
- `router.rs` / admin catalog：`dead_tier(pid, model)`。
- `admin/handlers.rs`：`GET /breaker` 增加 `host_dead` / `dead_pairs`；`DELETE` 增 `was_local_dead/was_cluster_dead/was_pair_dead` 与 `dead_pairs`；node-local 语义文档化。
- 测试：breaker_wrap 单测（pair/host/force/probe timeout/gauge/hook/prune）、admin_api、`tests/breaker_model_scope.rs`（real Pingora + wiremock + DB：sibling isolation、host-wide、4xx、passthrough、provider-scope rollback）。

### A8 413
- `proxy.rs` 的 `BodyOutcome::TooLarge` 删除 `drain_request_body()`，close 后立即 413。
- `terminate_mode::an_oversized_body_gets_a_prompt_413_without_draining_the_rest`。

## 3. 验证结果（本地实测）

| 门 | 结果 |
|---|---|
| `cargo fmt --all -- --check` | 见最终门禁 |
| `cargo test -p hydra-core` | **239 passed**, 0 failed |
| `cargo test -p hydra-server --features server,db-postgres` | **571 passed**, 0 failed |
| `cargo test -p hydra-server --features server,cluster-redis,usage-clickhouse,usage-greptimedb,db-postgres` | all pass, 1 ignored (live ClickHouse) |
| `cargo test -p hydra-server --features server,cluster-redis,usage-clickhouse,usage-greptimedb,db-mysql` | all pass, 1 ignored |
| clippy PG / optional / MySQL | `-D warnings` clean |
| `integration/run-crud-local.sh` (PG) | **108/108 CRUD passed**；check_error_contract **109 checked, 0 violations**；`environment/init.py` shipped-template seed passed；exit 0 |
| targeted e2e | `breaker_model_scope` 5/5；`terminate_mode` 46/46（含 path/413）；`admission` 14/14 |
| `scripts/check_source_purity.cjs` | clean; 0 production expect/unwrap/panic |
| `scripts/check_documented_env/metrics/defaults`、`check_ci_wiring`、`check_gate_entries` | pass |
| `scripts/check_public_claims.cjs` | 810 == 810 (239 core + 571 server), date 2026-12-18 |

## 4. 兼容 / 回滚 / 残余

- DB schema、Redis key 格式不变；admin JSON 仅 additive。pair dead 为节点本地状态；Redis 仍只投票 host。混合版本旧节点仍 provider 级，pair 隔离需全部升级后完整。
- `DELETE /api/v1/breaker/{id}` 节点本地；peer 通过既有 vote TTL/sync 收敛。
- `HYDRA_BREAKER_SCOPE=provider` 无需重部署即可恢复旧的全 provider 连带熔断。
- A1 是计费可见修正：历史行不回填；新行 Anthropic `tokens_in` 包含 cache read+creation；`cache_hit_tokens` 仍是 read。
- A3 新 400 与 A8 close-without-drain 是行为变化，已更新 ops/API 文档。
- SSE 仍保留 64 KiB tail cap；>64 KiB 的单条 echoing event 有残余丢 usage 窄带（本轮按 oracle 决定保留，避免 32 MiB 内存/CPU 风险）。
- `run-crud-local.sh` 的 `init.py` 需要 harness 注入本次 data-plane `data_url`；已修 `integration/run-crud-local.sh`（只影响测试 harness），全套 e2e exit 0。

## 5. 结论

A1–A8 均按 oracle 选择的 contract-fidelity 方案落地，保留了 Hydra 的 PostgreSQL/MySQL、internal auth、Redis host-vote 架构；关键行为有单元、真实 Pingora e2e 与 CRUD/e2e 证据。仅余节点本地 pair 状态、混合版本、SSE 64 KiB 与既有 init.py 种子问题，均为已记录残余。
