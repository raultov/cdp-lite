# Changelog

All notable changes to this project are documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.1.0/),
and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [Unreleased]

## [0.3.5] - 2026-12-27

### Fixed

- A message nested 128 levels of JSON deep or more, which serde_json refuses by
  default, was dropped: a reply left its command to its timeout, as if Chrome
  had not answered, and an event was lost without a word. `DOM.getDocument` with
  `depth: -1` on a page some 60 elements deep was enough, and so were
  `Runtime.evaluate` with `returnByValue` of a value nested 125 levels deep and
  `HeapProfiler.stopSampling` after a recursion of some 60 calls, whose profile
  was lost. Messages up to 320 levels deep are now read; Chrome sends no more
  than some 300 (#5).
- A command whose reply still cannot be parsed fails at once, with the reason,
  instead of at its timeout (#5).

### Added

- `CdpError::UnreadableReply { method, source }`, the error of such a command,
  which was `CdpError::Timeout`. Chrome has run it by then.

## [0.3.4] - 2026-12-24

### Fixed

- Dropping every clone of a client (each `BrowserClient` and `Tab` holds one)
  did not close its connection: the socket and its reader task stayed until the
  process ended, and Chrome kept the client's sessions, so a page its debugger
  had paused stayed frozen. The socket is now closed once the commands already
  queued are written (#4).

### Changed

- An `EventFilter` or a `subscribe()` receiver kept after the last client was
  dropped went on getting events; its stream now ends. Keep a client for as
  long as you read events.

## [0.3.3] - 2026-12-04

### Fixed

- A message holding a lone UTF-16 surrogate escape (`\ud800`: a page's string
  with half of a pair, returned, thrown or logged) ended the connection:
  serde_json refuses such an escape, and the reader stopped at the first
  message it could not parse, failing every pending command with
  `Disconnected`. Each lone surrogate escape is now read as U+FFFD, and a
  message that still cannot be parsed is skipped, logged with its size only:
  a reply among them gets to no command, which fails at its timeout instead
  (browser-control-mcp#262).

## [0.3.2] - 2026-11-08

### Fixed

- A command future dropped before its reply (a lost `select!` branch, an
  aborted task, an outer timeout shorter than the default one) left its reply
  slot in the pending-request map until Chrome answered, or for the life of the
  connection if it never did. The slot is now freed whenever the future ends,
  including when the command could not be written (#2).

### Added

- `CdpClient::send_raw_command_no_reply`,
  `CdpClient::send_raw_command_to_session_no_reply` and
  `Tab::send_raw_command_no_reply`: write a command without registering a reply
  slot; a reply, if any, is discarded.

## [0.3.1] - 2026-10-25

### Fixed

- A CDP message over 16 MiB (a huge `Runtime.evaluate` result, a big page's
  HTML, a long script source) closed the connection: tungstenite's default
  frame limit is 16 MiB and Chrome sends each message in one frame, so the
  reply never arrived and every later command failed with `Disconnected`.
  Connections now accept messages and frames up to 256 MiB.

### Added

- `client::MAX_MESSAGE_SIZE` (256 MiB), the largest message a connection
  accepts.

## [0.3.0] - 2026-10-04

### Added

- `CdpError::Lagged { skipped: u64 }` — a typed signal carrying how many events
  a subscriber missed because it fell behind the event channel. A consumer that
  caches event-derived state can key a resynchronisation off it instead of
  trusting a cache that is silently stale.
- `CdpClient::connect_with_capacity` / `BrowserClient::connect_with_capacity`
  and the `client::EVENT_CHANNEL_CAPACITY` constant (4096), so a session driving
  many tabs can size the shared event ring explicitly.

### Changed

- **Breaking:** `CdpError` is now `#[non_exhaustive]`. Match with a wildcard arm
  and adding variants will stop being a breaking change.
- **Breaking:** an event-stream lag is reported as `CdpError::Lagged` rather than
  `CdpError::InternalError` with a formatted string. Consumers that matched on
  the error text must switch to matching the variant.
- The default event channel grew from 128 to `EVENT_CHANNEL_CAPACITY` (4096).
  Measured on a real Chrome 153 session, a single tab emits only ~130 events per
  navigation, so the old size never overflowed there — but the ring is shared by
  **every** tab and domain of one connection, so 128 was sized for a page rather
  than for a browser session. This is headroom, not a fix.
- A lagged subscriber keeps working: it is handed the dropped count and then
  keeps receiving everything it did not miss.

### Fixed

- `test_broadcast_lagged_error` asserted on error text through a `match` with a
  catch-all arm, so it passed for every error variant including unrelated ones.
  It now asserts the typed `Lagged` and the exact dropped count.

## [0.2.0] - 2026-08-22

### Added

- **Multi-tab support** — drive several tabs of the same browser over a single
  WebSocket connection using CDP flat sessions:
  - `browser::BrowserClient` connects to the browser-level endpoint
    (`/json/version`) and can `list_tabs`, `list_targets`, `attach`,
    `attach_to_all_tabs`, `new_tab`, `close_tab` and `set_discover_targets`.
  - `tab::Tab` is the per-tab handle: scoped commands (`send_raw_command`),
    scoped events (`on_domain`, `events`), plus `activate`, `close` and
    `detach`.
  - `CdpClient::send_raw_command_to_session` sends a command routed by
    `sessionId`.
  - `CdpClient::connect` opens a connection to an already-known WebSocket
    debugger URL.
  - `rest_client::get_browser_websocket_url` resolves the browser endpoint.
  - `WsCommand`/`WsResponse` gained an optional `sessionId`, omitted from the
    wire when unused.
  - `EventFilter::for_session` / `CdpClient::on_domain_for_session` filter
    events by tab.
- New examples: `multi_tab.rs` (tab lifecycle) and `multi_tab_parallel.rs`
  (concurrent page loads over one socket).
- `clippy.toml` with lowered quality-gate thresholds (max 50-line functions,
  max complexity 15, max 4 arguments).
- `CHANGELOG.md`.

### Changed

- Refactored `CdpClient::connect` into smaller tasks (`write_commands`,
  `read_messages`, `route_message`, `fail_pending_requests`) to satisfy the
  new thresholds; the reader/writer task behaviour is unchanged.
- Refactored `proxy_usage.rs` and `breakpoints_usage.rs` examples to satisfy
  the new thresholds, preserving their behaviour.

## [0.1.3] - 2026-07-19

### Fixed

- Target selection no longer attaches to the DevTools front-end
  (`devtools://devtools/...`), which Chrome reports as a `page` target when
  DevTools is open and could hijack every command. See
  [issue #1](https://github.com/raultov/cdp-lite/issues/1).

### Added

- Target selection prefers real web pages (`http`, `https`, `file`, `about`)
  over Chrome-internal pages like `chrome://newtab/`.
- GitHub Actions CI workflow (`rust.yml`).

### Changed

- Test suite for target selection moved to `wiremock`, so HTTP behaviour is
  tested without a live browser.

## [0.1.1] - 2026-01-18

First published release.

### Added

- Asynchronous WebSocket client for the Chrome DevTools Protocol.
- Raw command dispatch (`send_raw_command`) with timeout handling and
  protocol-error mapping.
- Event subscription and per-domain filtering (`on_domain`).
- Automatic target discovery through `GET /json/list`.
- Usage examples: `simple`, `filter_domains`, `runtime_usage`,
  `breakpoints_usage`, `proxy_usage`.

[Unreleased]: https://github.com/raultov/cdp-lite/compare/v0.3.5...HEAD
[0.3.5]: https://github.com/raultov/cdp-lite/compare/v0.3.4...v0.3.5
[0.3.4]: https://github.com/raultov/cdp-lite/compare/v0.3.3...v0.3.4
[0.3.3]: https://github.com/raultov/cdp-lite/compare/v0.3.2...v0.3.3
[0.3.2]: https://github.com/raultov/cdp-lite/compare/v0.3.1...v0.3.2
[0.3.1]: https://github.com/raultov/cdp-lite/compare/v0.3.0...v0.3.1
[0.3.0]: https://github.com/raultov/cdp-lite/compare/v0.2.0...v0.3.0
[0.2.0]: https://github.com/raultov/cdp-lite/compare/v0.1.3...v0.2.0
[0.1.3]: https://github.com/raultov/cdp-lite/compare/v0.1.1...v0.1.3
[0.1.1]: https://github.com/raultov/cdp-lite/releases/tag/v0.1.1
