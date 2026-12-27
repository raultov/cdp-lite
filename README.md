# cdp-lite

[![License: MIT](https://img.shields.io/badge/License-MIT-yellow.svg)](https://opensource.org/licenses/MIT)
[![Rust](https://img.shields.io/badge/rust-stable-brightgreen.svg)](https://www.rust-lang.org)

**cdp-lite** is a lightweight, asynchronous, and low-overhead Rust client for the **Chrome DevTools Protocol (CDP)**.

Unlike heavier frameworks, `cdp-lite` focuses on providing a minimal and fast interface to interact with Chromium-based browsers via WebSockets. It is designed for developers who need raw control, high performance, and a small binary footprint.

---

## ✨ Features

* **Zero Bloat:** Minimal dependencies and no unnecessary abstractions.
* **Fully Asynchronous:** Built on top of `tokio` and `tungstenite`.
* **Low Overhead:** Efficient command/event dispatching using `oneshot` and `broadcast` channels.
* **Direct Protocol Access:** Send any CDP command and receive raw JSON responses.
* **Event Filtering:** Subscribe to specific protocol domains (Page, Network, Debugger, etc.) with ease.
* **Multi-Tab Control:** Drive many tabs of the same browser over a single WebSocket using CDP flat sessions.

---

## 🚀 Quick Start

Add this to your `Cargo.toml`:

```toml
[dependencies]
cdp-lite = "0.1.0"
tokio = { version = "1", features = ["full"] }
serde_json = "1.0"
```

---

## 🕹️ Basic Usage
```rust
use cdp_lite::error::CdpResult;
use cdp_lite::protocol::NoParams;
use serde::Serialize;
use std::time::Duration;

#[tokio::main]
async fn main() -> CdpResult<()> {
    // 1. Connect to a running Chrome instance
    // Run chrome with: --remote-debugging-port=9222
    let cdp_client = cdp_lite::client::CdpClient::new("127.0.0.1:9222", Duration::from_secs(1)).await?;

    // 2. Enable necessary domains
    cdp_client.send_raw_command("Page.enable", NoParams).await?;

    // 3. Navigate to a URL
    let response = cdp_client.send_raw_command("Page.navigate", json!({"url": "https://www.rust-lang.org"})).await?;

    println!("Navigating to Rust homepage...");
    Ok(())
}
```
---

## 📂 Advanced examples

You can find complete, ready-to-run examples in the [examples/](https://github.com/raultov/cdp-lite/tree/master/examples) directory:
* `breakpoints_usage.rs`: Basic breakpoints in JavaScript upon execution (Debugger domain).
* `filter_domains.rs`: How to subscribe to different browser events.
* `runtime_usage.rs`: Using the Runtime domain.
* `proxy_usage.rs`: Authenticating the browser against a Proxy Server.
* `multi_tab.rs`: Controlling several tabs of the same browser at once.
* `multi_tab_parallel.rs`: Loading several pages concurrently, one tab each, over a single connection.

---

## 🗂️ Multiple Tabs

`CdpClient` attaches to one page and stays there. To drive several tabs, connect to the
**browser** endpoint with `BrowserClient`: it opens a single WebSocket and multiplexes every
tab over it as a CDP *flat session*, giving you one `Tab` handle per tab.

```rust
use cdp_lite::browser::BrowserClient;
use cdp_lite::protocol::NoParams;
use serde_json::json;
use std::time::Duration;

let browser = BrowserClient::connect("127.0.0.1:9222", Duration::from_secs(5)).await?;

// Inspect what is open, attach to it, or open new tabs.
for info in browser.list_tabs().await? {
    println!("{} -> {}", info.target_id, info.url);
}
let existing = browser.attach_to_all_tabs().await?;
let docs = browser.new_tab("https://docs.rs").await?;

// Commands and events are scoped to a single tab.
docs.send_raw_command("Page.enable", NoParams).await?;
docs.send_raw_command("Page.navigate", json!({ "url": "https://crates.io" })).await?;

let mut page_events = docs.on_domain("Page"); // only this tab's events

docs.activate().await?; // bring it to the foreground
docs.close().await?;    // or browser.close_tab(id)
```

| Method | Purpose |
| --- | --- |
| `BrowserClient::connect(host, timeout)` | Connect to the browser endpoint (`/json/version`) |
| `BrowserClient::connect_with_capacity(host, timeout, cap)` | Same, with an explicit event-ring size |
| `list_tabs()` / `list_targets()` | Enumerate tabs (or every target) |
| `attach(target_id)` / `attach_to_all_tabs()` | Get a `Tab` for existing tabs |
| `new_tab(url)` / `close_tab(target_id)` | Open and close tabs |
| `set_discover_targets(bool)` | Emit `Target.targetCreated` / `targetDestroyed` events |
| `Tab::send_raw_command(..)` | Send a command to that tab only |
| `Tab::send_raw_command_no_reply(..)` | Write a command to that tab without waiting for its reply |
| `Tab::on_domain(d)` / `Tab::events()` | Stream that tab's events |
| `Tab::activate()` / `close()` / `detach()` | Focus, close, or stop listening |

> **Backwards compatible:** this is purely additive. `CdpClient::new` still connects straight to a
> page target and never puts a `sessionId` on the wire, so existing code behaves exactly as before.

---

## 📡 Event Subscription

`cdp-lite` allows you to listen to specific protocol domains without overhead. You can spawn multiple listeners for different domains simultaneously:

```rust
// Create a stream for Network events
let mut network_events = client.on_domain("Network");

tokio::spawn(async move {
    while let Some(Ok(event)) = network_events.next().await {
        if event.method == "Network.requestWillBeSent" {
            println!("Request made to: {}", event.get_param_str("documentURL").unwrap_or("unknown"));
        }
    }
});
```

### Large messages

A connection accepts WebSocket messages up to `client::MAX_MESSAGE_SIZE`
(256 MiB, as Puppeteer). Chrome sends each CDP message in one frame, and the
WebSocket library's default 16 MiB frame limit used to close the connection on
a larger reply (a huge `Runtime.evaluate` result, a big page or script source).

### Deeply nested messages

serde_json refuses JSON nested 128 levels deep or more by default, and a message
that describes a tree nests with it: `DOM.getDocument` with `depth: -1` takes two
levels per level of the page, so one some 60 elements deep was enough to lose the
reply. A connection reads messages up to 320 levels deep. Chrome sends no more
than some 300 (measured on 158): past that a command fails with Chrome's own
error (`CBOR: stack limit exceeded`), and an event (`DOM.setChildNodes`, after
`DOM.requestChildNodes` with `depth: -1`) crashes the tab. For a page that deep
ask for something flat, such as `DOMSnapshot.captureSnapshot`.

### Lone surrogates and unparsable messages

A page can hold a string with half of a UTF-16 surrogate pair (`'a\ud800'`),
which Chrome writes in its JSON as the escape `\ud800`. Rust strings cannot
hold it and serde_json refuses it, so such a message, a reply or an event (a
console message), used to end the connection. Every message now has each lone
surrogate escape replaced by `\ufffd` (U+FFFD) before it is parsed, as
`String.prototype.toWellFormed` does in the page; a surrogate pair is kept. A
message that still cannot be parsed is logged (its size, never its content)
and skipped: it no longer closes the connection. If it answers a command, that
command fails at once with `CdpError::UnreadableReply`, which gives the reason.
Chrome has run it by then: sending it again repeats its effects.

### Fire-and-forget commands and cancellation

Dropping a command future before its reply arrives (a lost `tokio::select!`
branch, an aborted task, an outer timeout) is safe: its reply slot is freed
right away and a late reply is discarded.

When you do not need the reply at all — for instance a command sent to a page
blocked by a JavaScript dialog or a debugger pause, which Chrome only runs once
the page answers again — use `send_raw_command_no_reply` (also
`send_raw_command_to_session_no_reply` and `Tab::send_raw_command_no_reply`).
It queues the command and returns immediately, without registering a reply slot:

```rust
tab.send_raw_command_no_reply("Emulation.clearDeviceMetricsOverride", NoParams)?;
```

### Closing a connection

A connection closes when the last handle to it is dropped: `CdpClient` and its
clones, and the `BrowserClient` and `Tab`s that share it. Commands already
queued are written first. Chrome then ends the sessions of that connection: a
page its debugger had paused runs again, and a browser context created with
`disposeOnDetach` is disposed of. The tabs themselves stay open.

An event stream (`on_domain`, `events`, `subscribe`) does not keep the
connection open: it ends with it. Keep a handle for as long as you read events.

### Event loss and `CdpError::Lagged`

One connection carries the events of every domain of every attached tab through
a single ring (`client::EVENT_CHANNEL_CAPACITY`, 4096 by default; raise it with
`connect_with_capacity` when driving many tabs). If a listener falls behind, the
events it could not read are **dropped** and the stream yields:

```rust
CdpError::Lagged { skipped: 6 }
```

The listener then keeps working and receives everything it did not miss. Nothing
is discarded silently: `skipped` is exactly how many events went missing.

If your listener maintains a cache of event-derived state (a tool registry, a
request log, ...), treat `Lagged` as "that cache is now incomplete" and rebuild
it from the source — for example by re-sending the domain's `*.enable` command,
which makes Chrome replay its authoritative state.

---

## 📖 Why cdp-lite?

Most Rust libraries for Chrome are high-level wrappers that abstract the protocol. While useful, they can be restrictive for:
* **Security Research:** Precise control over frame interception and debugger state.
* **High-Performance Scrapers:** Minimizing CPU and memory usage per browser instance.
* **Custom Tooling:** Building specialized debugging or profiling tools.

**cdp-lite** stays out of your way and gives you the "wire" directly.

---

## 📜 License

This project is licensed under the **MIT License**. It is free to use, modify, and distribute, even for commercial purposes. See the [LICENSE](LICENSE) file for more details.

---

## 🤝 Contributing

Contributions are welcome! Since this is a "lite" library, the focus is on maintaining a small footprint, high stability, and idiomatic asynchronous Rust. Feel free to open issues or submit pull requests.
