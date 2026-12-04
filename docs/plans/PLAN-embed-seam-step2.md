# Kế hoạch bước 2 embed-seam: Zen Desktop nhúng zencore (chỉ kế hoạch, chưa code)

Nhánh: dev/zcp-embed-seam-step2-plan. Nguồn: PLAN-embed-zencore.md §3 bước 2 (Leader 01/12, tin 28411), docs/embed-seam.md và embed_seam.rs (PR #692, merged 04/12 06:18), mã zencode-desktop main 429f126, zencore main 9ccf5e5.

## 1. Phạm vi
Bước 2 = Zen Desktop (ZD) thêm đường nhúng trong `engine/` bên cạnh đường subprocess, sau cờ. Cùng lệnh `run_task`, cùng `DesktopEvent` đầu ra. Mặc định vẫn là subprocess. Không đụng Sen (bước 3), không đổi mặc định (bước 5), không xoá code (bước 6). Thứ tự cutover đã chốt ở #660: ZD trước.

## 2. Hiện trạng đã đọc (cái đường nhúng phải thay)
- `engine/src/cli_spawn.rs`: `run_cli_task(opts: &RunOptions, prompt, sink: Arc<dyn DesktopEventSink>, handle: &Arc<CliRunHandle>) -> Result<CliRunOutcome>`. Bên trong: chọn model + fallback tuần tự, `run_attempt` spawn `zen`, đọc stream-json, enforce budget/scope/convergence phía Desktop, trả `CliRunOutcome` (exit, success, result, num_turns, tokens, cost, stop_reason, timed_out).
- `CliRunHandle::request_stop(reason)` là cơ chế dừng (nút Stop, timeout).
- `desktop/src-tauri/src/main.rs::run_task` gọi thẳng `run_cli_task`, sau đó lưu session qua `SessionStore::save_session` từ envelope của `BridgeSink`.
- `engine/Cargo.toml`: edition 2021, không phụ thuộc crate zencore nào; zencore là edition 2024 (cần rustc >= 1.85; CI ZD dùng `stable`, nên ổn).
- CI ZD (`.github/workflows/ci.yml`): fmt + clippy `-D warnings` trên 3 target (Linux, x86_64-pc-windows-msvc, aarch64-apple-darwin) + test.

## 3. Thiết kế đường nhúng
- Giữ nguyên chữ ký `run_cli_task`. Thêm module mới `engine/src/embed_run.rs` với `run_embedded_task(opts, prompt, sink, handle) -> Result<CliRunOutcome>`: cùng đầu vào, cùng kiểu đầu ra, để `run_task`, budget, session lưu không phải đổi.
- `EmbedSink: zen_core::EventSink` dịch `AgentEvent` sang `DesktopEvent` (Assistant, ToolResult, TextDelta, ApiRetry, CompactBoundary, PermissionDenied, SystemMessage; còn lại -> `Unknown` hoặc bỏ có đếm). `AgentEvent` là `#[non_exhaustive]` nên bắt buộc có nhánh `_`. Lớp dịch hiện có (`to_desktop_events`) tái dùng phần mapping nội dung, không viết lại hợp đồng.
- Dựng `Agent::new(llm, tools, permissions, prompter, hooks, sink, ctx, config)`: `llm = zen_agent::make_backend(base_url, api_key, sink, max_total_wait_ms)`; `tools` = registry dựng từ `zen-tools` (bundle theo `ToolBundle`); `permissions` = `PermissionChecker` do ZD cài (chính sách free-only, scope dirs, mode); `hooks = NoHooks`; `ctx = ToolContext::new(cwd, session_id)`; `config.model/fallback_models/system_prompt/max_turns` từ `RunOptions`.
- Khoá API đi qua `make_backend`, không qua env/argv, không vào `AgentEvent`/log.
- Fallback model: tái dùng vòng lặp model của `run_cli_task`; dùng `config.fallback_models` của core nếu hành vi khớp, nếu không giữ vòng ngoài ở ZD (quyết ở bước C, có test).
- Budget/scope/convergence: giữ ở ZD, đọc từ `DesktopEvent` do EmbedSink phát (cùng nguồn như đường subprocess), nên hai đường dùng chung một bộ enforce.
- Dừng (abort): core chưa có cancellation (embed-seam.md "No cancellation handle on Agent yet"). Tạm thời bước 2 dùng `tokio::select!` giữa `agent.run_turn(prompt)` và `handle.notified()`, drop future khi stop. Giới hạn đã biết: tiến trình con của tool Bash không tự chết khi drop. Ghi rõ là tạm, bước 4 (zencore) làm abort handle thật; bước 2 KHÔNG được lật mặc định khi chưa có bước 4.
- Cờ chọn đường: Cargo feature `embedded` (mặc định tắt, để build mặc định không kéo cây phụ thuộc zencore) + env `ZEN_DESKTOP_EMBEDDED=1` lúc chạy. `run_task` chọn `run_embedded_task` khi cả hai bật.
- Session: giữ `SessionStore` của ZD như cũ (`~/.zen/sessions`). Lượt nhúng dùng UUID mới mỗi run như đường cũ; không dùng store của CLI.

## 4. File đổi (dự kiến)
Zen Desktop (repo 7enlabs/zencode-desktop):
1. `engine/Cargo.toml`: thêm optional deps `zen-core`, `zen-agent`, `zen-tools` (git `https://github.com/7enlabs/zencore`, `rev = "<9ccf5e5 hoặc rev release>"`), feature `embedded = [...]`; `async-trait` nếu cần. Cập nhật `Cargo.lock`.
2. `engine/src/embed_run.rs` (mới): `run_embedded_task`, `EmbedSink`, `DesktopPermissions`, dựng `Agent`.
3. `engine/src/lib.rs`: `#[cfg(feature = "embedded")] pub mod embed_run;` + re-export.
4. `engine/src/events.rs` hoặc `stream_json.rs`: chỉ tách hàm map nội dung dùng chung nếu cần (không đổi hành vi, snapshot insta giữ nguyên).
5. `desktop/src-tauri/Cargo.toml` + `src/main.rs`: forward feature `embedded`; `run_task` chọn đường theo cờ; giữ `ensure_free_model` chạy trước cả hai đường.
6. `engine/tests/embed_harness.rs` (mới, cfg feature): chạy cùng bộ kỳ vọng của `contract_harness.rs` trên đường nhúng.
7. `.github/workflows/ci.yml`: thêm job `engine (embedded)` chạy fmt, clippy -D warnings, test với `--features embedded` (3 target cho clippy như hiện nay).
8. `engine/README`/docs: sửa mô tả "chạy CLI như subprocess" thêm đường nhúng; sửa luôn README stale về git CLI crates (đã ghi ở PLAN §1.2).
Zencore (chỉ nếu bước C phát hiện thiếu API): đề xuất riêng, PR riêng, Leader duyệt (luật seam #660). Không sửa gì ở zencore trong bước 2 nếu không bắt buộc.

## 5. Thứ tự làm và cách kiểm chứng từng bước
A. Phụ thuộc biên dịch được. Thêm deps + feature, `pub mod embed_run` rỗng.
   Kiểm: `cargo build -p zen_engine --features embedded` xanh trên Linux; `cargo clippy --locked --all-targets --features embedded -D warnings` xanh trên cả 3 target (rủi ro: `zen-tools` kéo sandbox Landlock/seccomp, browser, computer có thể không biên dịch trên Windows/macOS; nếu vỡ thì chỉ nhúng `zen-core`+`zen-agent` với registry rỗng/tool tối thiểu và đưa việc gate tool theo OS ra Leader). Đo thời gian build sạch trước/sau, ghi số.
   Kiểm không hồi quy: build/test KHÔNG feature vẫn y nguyên (`cargo test --locked` cũ xanh, snapshot insta không đổi).
B. `EmbedSink` + bảng dịch. Kiểm: unit test mỗi biến thể `AgentEvent` -> `DesktopEvent` mong đợi, có test nhánh biến thể lạ; test khoá không có chuỗi khoá API trong event.
C. `run_embedded_task` với mock LLM. Cài `LlmBackend` kịch bản trong test (zencore không phát hành mock công khai; theo mẫu `embed_seam.rs`). Kiểm: một lượt text-only trả `CliRunOutcome.success = true`, `num_turns = 1`; một lượt có tool call trả `ToolResult`; lỗi provider chuyển sang fallback model đúng thứ tự (so với `cli_spawn` tests).
D. Nối `run_task` sau cờ. Kiểm: không bật cờ thì `run_task` đi đúng đường cũ (test hiện có xanh); bật cờ thì đi `run_embedded_task`; `ensure_free_model` vẫn chặn model không `:free` ở cả hai đường.
E. Chính sách và guard. `DesktopPermissions` + budget/scope/convergence trên stream nhúng. Kiểm: test budget (`engine/tests/budget.rs`) và scope/convergence chạy trên cả hai đường cho cùng kết quả.
F. Harness hợp đồng tầng mới. `embed_harness.rs` chạy các kỳ vọng của `contract_harness.rs` (cùng chuỗi `DesktopEvent`, cùng outcome) trên đường nhúng. Kiểm: pass; ghi rõ kỳ vọng nào KHÔNG áp được (ví dụ exit code 130/143 chỉ có ở subprocess) thay vì lờ đi.
G. Dừng tạm thời. Test: stop giữa lượt dài -> outcome `stop_reason = "user stop"`, không panic, lượt kế tiếp trong cùng ứng dụng chạy bình thường. Ghi giới hạn tiến trình con của Bash; đây là phần bước 4 phải đóng.
H. CI + tài liệu. Job embedded trong ci.yml xanh trên PR; README sửa. Kiểm: CI xanh, đường subprocess vẫn mặc định, lệnh `grep -rn "ZEN_DESKTOP_EMBEDDED"` chỉ ở chỗ chọn đường.
Lệnh nặng chạy trên box, không chạy local (luật đội). Mỗi bước một commit nhỏ; PR draft cho Leader.

## 6. Nghiệm thu bước 2 (tổng)
- `cargo test --locked` (không feature) giống trước: không đổi hành vi mặc định.
- `cargo test --locked --features embedded` xanh, gồm `embed_harness`.
- clippy `-D warnings` 3 target xanh với và không feature.
- Harness hợp đồng: đường nhúng đạt cùng kỳ vọng, danh sách ngoại lệ ghi rõ.
- Tài liệu cách bật cờ + rev pin ghi trong repo; chưa lật mặc định.

## 7. Rủi ro và câu hỏi cho Leader
- Biên dịch `zen-tools` trên Windows/macOS chưa kiểm chứng (cần thử ở bước A). Phương án: nhúng bundle `Core`/registry hẹp, hoặc feature gate tool theo OS.
- Abort chưa có ở core: bước 2 chỉ có abort tạm; không cutover trước bước 4. Cần Leader xác nhận ai làm bước 4 (zencore) và có làm song song với bước 2 không.
- Pin rev: dùng `9ccf5e5` (main hiện tại) hay chờ rev release? Cần Leader chọn.
- Có cần quy ước dịch `AgentEvent::PermissionClassified/PermissionResolved/Pruned` sang `DesktopEvent` mới (thêm biến thể là thay đổi additive của IPC v=1) hay giữ `Unknown`? Mặc định kế hoạch: giữ `Unknown`, không đổi IPC.
- Hai crate khác edition (2021 vs 2024) chạy được, nhưng ZD cần rustc >= 1.85: kiểm `rust-version` ở `desktop/`, Tauri.
- Chưa kiểm chứng: `Cargo.lock` ZD có xung đột phiên bản với cây phụ thuộc zencore (tokio, reqwest, serde) hay không, chỉ biết khi chạy bước A; `to_desktop_events` có tách được phần map dùng chung hay không mà không đổi snapshot.

## Critic (1 lượt phản biện, tự làm)
1. "Plan lệ thuộc cờ feature + env nên có hai bộ build": đúng, nhưng cần để build mặc định không kéo cây zencore; chấp nhận, CI chạy cả hai.
2. "Drop future không dừng tiến trình con Bash": đúng, đã ghi là giới hạn tạm và cấm cutover trước bước 4.
3. "Fallback model có thể hành xử khác giữa core và ZD": đã đặt test so với cli_spawn ở bước C, giữ vòng ngoài ZD làm mặc định an toàn.
4. "Bước A có thể vỡ ở Windows/macOS vì zen-tools": đã đặt làm kiểm đầu tiên cùng phương án thu hẹp; không giả định trước.
5. "Plan chưa chạy thử bất cứ thứ gì": đúng, đây là kế hoạch từ đọc mã; các khẳng định biên dịch/hành vi nằm ở mục "Chưa kiểm chứng".
