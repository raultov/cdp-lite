use crate::error::{CdpError, CdpResult};
use crate::event_filter::EventFilter;
use crate::nesting::parse;
use crate::protocol::{WsCommand, WsResponse};
use crate::rest_client::get_websocket_url;
use crate::well_formed::well_formed;
use futures_util::stream::{SplitSink, SplitStream};
use futures_util::{SinkExt, StreamExt};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::net::TcpStream;
use tokio::sync::broadcast;
use tokio::sync::mpsc;
use tokio::time::timeout;
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::tungstenite::protocol::WebSocketConfig;
use tokio_tungstenite::{MaybeTlsStream, WebSocketStream, connect_async_with_config};
use tracing::{debug, error, trace};

type CdpWebSocket = WebSocketStream<MaybeTlsStream<TcpStream>>;

/// Capacity of the event broadcast ring of a single connection.
///
/// One ring carries the events of **every** domain of **every** attached tab,
/// so it must be sized for the whole browser session rather than for one page.
/// A subscriber that falls behind the ring loses the skipped events and is
/// told so via [`crate::error::CdpError::Lagged`]; nothing is silently
/// discarded without notice.
///
/// Overridable per connection with [`CdpClient::connect_with_capacity`] when a
/// session drives many tabs at once.
pub const EVENT_CHANNEL_CAPACITY: usize = 4096;

/// Largest WebSocket message (and frame) a connection accepts: 256 MiB.
///
/// Chrome sends each CDP message in a single frame, so tungstenite's default
/// 16 MiB frame limit closed the connection on any larger reply (a huge
/// `Runtime.evaluate` result, a big page's HTML, a long script source), and
/// every later command failed with `Disconnected`. 256 MiB is what Puppeteer
/// accepts.
pub const MAX_MESSAGE_SIZE: usize = 256 << 20;

/// The WebSocket settings of every connection (see [`MAX_MESSAGE_SIZE`]).
fn websocket_config() -> WebSocketConfig {
    WebSocketConfig::default()
        .max_message_size(Some(MAX_MESSAGE_SIZE))
        .max_frame_size(Some(MAX_MESSAGE_SIZE))
}

/// What answers a command: its response, or why that could not be parsed.
type Reply = serde_json::Result<WsResponse>;

/// Commands awaiting the response that carries their `id`.
///
/// One map per connection, shared with the reader task: a browser-level
/// connection routes the responses of every attached tab through it, which is
/// why command ids are allocated globally rather than per session.
type PendingRequests = Arc<Mutex<HashMap<u64, oneshot::Sender<Reply>>>>;

/// A connection to one CDP endpoint; clones share it.
///
/// Dropping the last clone closes the connection, once the commands already
/// queued are written ([`crate::browser::BrowserClient`] and
/// [`crate::tab::Tab`] each hold a clone). Chrome then ends the sessions of
/// the connection, and the event streams taken from it end too: keep a clone
/// for as long as you read them.
#[derive(Clone)]
pub struct CdpClient {
    command_tx: mpsc::UnboundedSender<String>,
    pending_requests: PendingRequests,
    event_tx: broadcast::Sender<WsResponse>,
    next_id: Arc<AtomicU64>,
    default_timeout: Duration,
    is_alive: Arc<AtomicBool>,
}

impl CdpClient {
    /// Connects to the first suitable **page** target advertised by
    /// `GET /json/list` on `host`.
    ///
    /// The returned client is bound to that single tab for its whole lifetime
    /// and never puts a `sessionId` on the wire. To drive several tabs over a
    /// single connection, use [`crate::browser::BrowserClient`] instead.
    pub async fn new(host: &str, default_timeout: Duration) -> CdpResult<Self> {
        let ws_url = get_websocket_url(host).await?;
        Self::connect(&ws_url, default_timeout).await
    }

    /// Connects to an already known WebSocket debugger endpoint.
    ///
    /// Useful when the endpoint was resolved elsewhere, and the building block
    /// [`crate::browser::BrowserClient`] uses to open the browser-level
    /// connection.
    pub async fn connect(ws_url: &str, default_timeout: Duration) -> CdpResult<Self> {
        Self::connect_with_capacity(ws_url, default_timeout, EVENT_CHANNEL_CAPACITY).await
    }

    /// Like [`CdpClient::connect`], with an explicit event-channel capacity.
    ///
    /// Raise `capacity` for browser-level connections driving many tabs at
    /// once: the ring is shared by every tab and domain of the connection, so
    /// a capacity sized for one page will overrun once the tab count grows.
    ///
    /// `capacity` of `0` is treated as `1`, the smallest usable ring.
    pub async fn connect_with_capacity(
        ws_url: &str,
        default_timeout: Duration,
        capacity: usize,
    ) -> CdpResult<Self> {
        let (ws_stream, _) =
            connect_async_with_config(ws_url, Some(websocket_config()), false).await?;
        let (ws_sink, ws_source) = ws_stream.split();

        let pending_requests: PendingRequests = Arc::new(Mutex::new(HashMap::new()));
        let (command_tx, command_rx) = mpsc::unbounded_channel::<String>();
        let (event_tx, _) = broadcast::channel(effective_capacity(capacity));
        let is_alive = Arc::new(AtomicBool::new(true));

        tokio::spawn(write_commands(ws_sink, command_rx));
        tokio::spawn(read_messages(
            ws_source,
            Arc::clone(&pending_requests),
            event_tx.clone(),
            Arc::clone(&is_alive),
        ));

        let next_id = Arc::new(AtomicU64::new(1));
        Ok(Self {
            command_tx,
            pending_requests,
            event_tx,
            next_id,
            default_timeout,
            is_alive,
        })
    }

    /// Receives every event of the connection.
    ///
    /// The receiver does not keep the connection open: it is closed once the
    /// last clone of the client is dropped.
    pub fn subscribe(&self) -> broadcast::Receiver<WsResponse> {
        self.event_tx.subscribe()
    }

    pub fn on_domain(&self, domain: &'static str) -> EventFilter {
        EventFilter::new(self.subscribe(), domain)
    }

    /// Same as [`CdpClient::on_domain`], but restricted to the events produced
    /// by one attached tab.
    ///
    /// On a browser-level connection every attached tab shares the same event
    /// stream, so filtering by domain alone would mix tabs together.
    pub fn on_domain_for_session(&self, domain: &'static str, session_id: &str) -> EventFilter {
        EventFilter::for_session(self.subscribe(), domain, session_id)
    }

    pub async fn send_raw_command<P: Serialize>(
        &self,
        method: &str,
        params: P,
    ) -> CdpResult<WsResponse> {
        self.dispatch(method, params, None).await
    }

    /// Sends a command scoped to a single attached tab.
    ///
    /// `session_id` comes from [`crate::tab::Tab::session_id`]; prefer
    /// [`crate::tab::Tab::send_raw_command`], which fills it in for you.
    pub async fn send_raw_command_to_session<P: Serialize>(
        &self,
        session_id: &str,
        method: &str,
        params: P,
    ) -> CdpResult<WsResponse> {
        self.dispatch(method, params, Some(session_id.to_string()))
            .await
    }

    /// Writes a command without waiting for, or keeping a slot for, its reply.
    ///
    /// The command is queued for the socket by the time this returns. Its
    /// reply, if Chrome ever sends one, is discarded as an unknown id. Use it
    /// for commands whose outcome does not matter or may never arrive, e.g. a
    /// command sent to a page blocked by a JavaScript dialog or a debugger
    /// pause, which Chrome only runs once the page answers again.
    pub fn send_raw_command_no_reply<P: Serialize>(
        &self,
        method: &str,
        params: P,
    ) -> CdpResult<()> {
        self.send_no_reply(method, params, None)
    }

    /// Same as [`CdpClient::send_raw_command_no_reply`], scoped to one attached
    /// tab.
    pub fn send_raw_command_to_session_no_reply<P: Serialize>(
        &self,
        session_id: &str,
        method: &str,
        params: P,
    ) -> CdpResult<()> {
        self.send_no_reply(method, params, Some(session_id.to_string()))
    }

    fn send_no_reply<P: Serialize>(
        &self,
        method: &str,
        params: P,
        session_id: Option<String>,
    ) -> CdpResult<()> {
        self.ensure_alive()?;
        self.write_command(&WsCommand {
            id: self.next_id.fetch_add(1, Ordering::SeqCst),
            method: method.to_string(),
            params: Some(params),
            session_id,
        })
    }

    fn ensure_alive(&self) -> CdpResult<()> {
        if self.is_alive.load(Ordering::SeqCst) {
            Ok(())
        } else {
            Err(CdpError::Disconnected)
        }
    }

    /// Serializes a command and hands it to the writer task.
    fn write_command<P: Serialize>(&self, cmd: &WsCommand<P>) -> CdpResult<()> {
        let json_payload = serde_json::to_string(cmd)?;
        self.command_tx.send(json_payload).map_err(|e| {
            self.is_alive.store(false, Ordering::SeqCst);
            CdpError::InternalError(format!("Failed to send command to writer task: {}", e))
        })
    }

    async fn dispatch<P: Serialize>(
        &self,
        method: &str,
        params: P,
        session_id: Option<String>,
    ) -> CdpResult<WsResponse> {
        self.ensure_alive()?;

        let id = self.next_id.fetch_add(1, Ordering::SeqCst);
        let (tx, rx) = oneshot::channel();

        {
            let mut map = self.pending_requests.lock().map_err(|_| {
                CdpError::InternalError(
                    "Mutex poisoned: another thread panicked while holding the lock".into(),
                )
            })?;
            map.insert(id, tx);
        }
        // From here on, every exit (error, timeout, or the caller dropping this
        // future) frees the reply slot.
        let _slot = PendingSlot {
            pending_requests: &self.pending_requests,
            id,
        };

        self.write_command(&WsCommand {
            id,
            method: method.to_string(),
            params: Some(params),
            session_id,
        })?;

        match timeout(self.default_timeout, rx).await {
            Ok(Ok(Err(source))) => Err(CdpError::UnreadableReply {
                method: method.to_string(),
                source,
            }),
            Ok(Ok(Ok(response))) => {
                if let Some(error_obj) = response.error {
                    return Err(CdpError::ProtocolError {
                        code: error_obj["code"].as_i64().unwrap_or(-1),
                        message: error_obj["message"]
                            .as_str()
                            .unwrap_or("Unknown CDP error")
                            .to_string(),
                    });
                }
                Ok(response)
            }
            Ok(Err(_)) => Err(CdpError::Disconnected),
            Err(_) => Err(CdpError::Timeout {
                method: method.to_string(),
                timeout: self.default_timeout,
            }),
        }
    }
}

/// Owns a command's entry in [`PendingRequests`] and removes it on drop.
///
/// Without it, a command future dropped before its reply (a lost `select!`
/// branch, an aborted task, a shorter outer timeout) left its sender in the
/// map until Chrome answered, or forever if it never did. Once the reply has
/// been routed the entry is already gone and the removal is a no-op.
struct PendingSlot<'a> {
    pending_requests: &'a PendingRequests,
    id: u64,
}

impl Drop for PendingSlot<'_> {
    fn drop(&mut self) {
        if let Ok(mut map) = self.pending_requests.lock() {
            map.remove(&self.id);
        }
    }
}

/// Applies the event-channel capacity policy.
///
/// `tokio::sync::broadcast` panics on a zero-capacity channel, and a ring of
/// one is the smallest thing that can carry a single event, so `0` degrades to
/// `1` instead of failing the connection.
fn effective_capacity(capacity: usize) -> usize {
    capacity.max(1)
}

/// Writer task: drains the command queue onto the socket.
///
/// Owning the sink here is what lets [`CdpClient`] stay `Clone`: every clone
/// pushes into the same queue instead of sharing a locked sink.
///
/// The queue ends when the last clone is dropped. The socket is closed then:
/// the reader task owns its other half, and would keep the connection, and
/// Chrome's sessions, open for as long as the browser does.
async fn write_commands(
    mut ws_sink: SplitSink<CdpWebSocket, Message>,
    mut command_rx: mpsc::UnboundedReceiver<String>,
) {
    let result: CdpResult<()> = async {
        while let Some(json_str) = command_rx.recv().await {
            debug!("About to send command {}", json_str);
            ws_sink.send(Message::Text(json_str.into())).await?;
        }
        Ok(())
    }
    .await;

    if let Err(e) = result {
        error!("Fatal error in CDP Writer task: {}", e);
    }

    // The reader task ends once the peer closes its side too.
    let _ = ws_sink.close().await;
}

/// Reader task: demultiplexes everything the browser sends back. A message
/// is read with its lone surrogate escapes replaced ([`well_formed`]) and as
/// deep as Chrome nests it ([`parse`]), and one that still cannot be parsed
/// only fails the command it answers ([`fail_unreadable`]): a single message
/// must never end the connection, and fail every pending command with it.
async fn read_messages(
    mut ws_source: SplitStream<CdpWebSocket>,
    pending_requests: PendingRequests,
    event_tx: broadcast::Sender<WsResponse>,
    is_alive: Arc<AtomicBool>,
) {
    let reader_result: CdpResult<()> = async {
        while let Some(result_stream) = ws_source.next().await {
            let msg = result_stream.map_err(CdpError::from)?;

            if let Message::Text(received_text) = msg {
                let text = well_formed(&received_text);
                match parse(&text) {
                    Ok(response) => route_message(response, &pending_requests, &event_tx, &text)?,
                    // Never the content: messages can carry page data.
                    Err(error) => {
                        debug!(
                            "Discarded an unparsable CDP message of {} bytes: {error}",
                            text.len()
                        );
                        fail_unreadable(&text, error, &pending_requests)?;
                    }
                }
            }
        }
        Ok(())
    }
    .await;

    is_alive.store(false, Ordering::SeqCst);

    match reader_result {
        Err(e) => debug!("CDP Connection lost due to error: {}", e),
        Ok(_) => debug!("CDP Connection closed by server/gracefully"),
    }

    fail_pending_requests(&pending_requests);
}

/// Hands a message to whoever is waiting for it.
///
/// Anything carrying an `id` answers a specific command; anything carrying a
/// `method` is an event and goes to every subscriber. On a browser-level
/// connection both kinds may also carry a `sessionId`, which subscribers use
/// to tell tabs apart.
fn route_message(
    response: WsResponse,
    pending_requests: &PendingRequests,
    event_tx: &broadcast::Sender<WsResponse>,
    raw_message: &str,
) -> CdpResult<()> {
    if let Some(id) = response.id {
        deliver(id, Ok(response), pending_requests)?;
    } else if let Some(ref method) = response.method {
        trace!("CDP Event: {}", method);
        let _ = event_tx.send(response.clone());
    } else {
        debug!(
            "Received unexpected message from CDP (no id, no method): {}",
            raw_message
        );
    }

    Ok(())
}

/// Gives `reply` to the command `id`, if it is still waiting for it.
fn deliver(id: u64, reply: Reply, pending_requests: &PendingRequests) -> CdpResult<()> {
    let mut map = pending_requests.lock().map_err(|_| {
        CdpError::InternalError(
            "Could not acquire mutex lock on pending requests cloned map".to_string(),
        )
    })?;

    if let Some(responder) = map.remove(&id) {
        trace!("Received expected id {} from CDP", id);
        let _ = responder.send(reply);
    } else {
        trace!("Discarded message with id {} (no listener found)", id);
    }

    Ok(())
}

/// The `id` of a message that cannot be parsed. serde_json skips the fields
/// not named here, however deep they nest.
#[derive(Deserialize)]
struct MessageId {
    id: Option<u64>,
}

/// Fails the command that `text`, an unparsable message, answers: it would
/// wait for its whole timeout. A message without an `id` that can be read (an
/// event, or no JSON at all) answers none.
fn fail_unreadable(
    text: &str,
    error: serde_json::Error,
    pending_requests: &PendingRequests,
) -> CdpResult<()> {
    match serde_json::from_str(text) {
        Ok(MessageId { id: Some(id) }) => deliver(id, Err(error), pending_requests),
        _ => Ok(()),
    }
}

/// Wakes every caller still waiting for a response once the socket is gone.
fn fail_pending_requests(pending_requests: &PendingRequests) {
    if let Ok(mut map) = pending_requests.lock() {
        debug!(
            "Closing {} pending requests due to disconnection",
            map.len()
        );
        map.clear(); // Dropping the 'oneshot' senders sends an Err to the receivers
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::Value;
    use std::time::Duration;

    /// Builds a client whose writer end is under the test's control, so no
    /// real browser or socket is involved.
    fn test_client(
        command_tx: mpsc::UnboundedSender<String>,
        event_tx: broadcast::Sender<WsResponse>,
        default_timeout: Duration,
    ) -> CdpClient {
        CdpClient {
            command_tx,
            pending_requests: Arc::new(Mutex::new(HashMap::new())),
            event_tx,
            next_id: Arc::new(AtomicU64::new(1)),
            default_timeout,
            is_alive: Arc::new(AtomicBool::new(true)),
        }
    }

    /// A reply over tungstenite's default 16 MiB frame limit (a huge
    /// `Runtime.evaluate` result, a big page or script source) reaches the
    /// caller instead of closing the connection.
    #[tokio::test]
    async fn test_reply_over_16_mib_is_received() {
        use tokio::net::TcpListener;
        // Given a server that answers any command with a 20 MiB reply in one frame
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let big = "x".repeat(20 << 20);
        tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let mut socket = tokio_tungstenite::accept_async(stream).await.unwrap();
            let Some(Ok(Message::Text(command))) = socket.next().await else {
                return;
            };
            let id = serde_json::from_str::<Value>(&command).unwrap()["id"].clone();
            let reply = serde_json::json!({"id": id, "result": {"value": big}});
            socket.send(Message::text(reply.to_string())).await.unwrap();
            let _ = socket.next().await;
        });
        let client = CdpClient::connect(&format!("ws://{address}"), Duration::from_secs(10))
            .await
            .unwrap();

        // When a command gets that reply
        let reply = client
            .send_raw_command("Runtime.evaluate", serde_json::json!({}))
            .await;

        // Then it arrives whole
        let reply = reply.expect("the 20 MiB reply should arrive");
        let value = reply.result.unwrap()["value"].as_str().unwrap().len();
        assert_eq!(value, 20 << 20);
    }

    /// A message holding a lone surrogate escape (a page's string with half
    /// of a pair, which Chrome writes as `\ud800`) reaches its caller with
    /// U+FFFD in its place, and a frame that still cannot be parsed is
    /// skipped: either one ended the connection, and every pending command
    /// failed with `Disconnected` (browser-control-mcp#262).
    #[tokio::test]
    async fn test_lone_surrogates_and_unparsable_frames_keep_the_connection() {
        use tokio::net::TcpListener;
        // Given a server that answers a command with a frame that is not JSON,
        // then an event and the reply, each holding "\ud800"
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let mut socket = tokio_tungstenite::accept_async(stream).await.unwrap();
            let Some(Ok(Message::Text(command))) = socket.next().await else {
                return;
            };
            let id = serde_json::from_str::<Value>(&command).unwrap()["id"].clone();
            let event = r#"{"method":"Runtime.consoleAPICalled","params":{"text":"c\ud800"}}"#;
            let reply = format!(r#"{{"id":{id},"result":{{"value":"a\ud800b"}}}}"#);
            for frame in ["not json {".to_string(), event.to_string(), reply] {
                socket.send(Message::text(frame)).await.unwrap();
            }
            let _ = socket.next().await;
        });
        let client = CdpClient::connect(&format!("ws://{address}"), Duration::from_secs(5))
            .await
            .unwrap();
        let mut events = client.on_domain("Runtime");

        // When a command gets those frames
        let reply = client
            .send_raw_command("Runtime.evaluate", serde_json::json!({}))
            .await;

        // Then the reply and the event arrive, with U+FFFD for the lone half
        let reply = reply.expect("the reply should arrive");
        assert_eq!(reply.result.unwrap()["value"], "a\u{FFFD}b");
        let event = timeout(Duration::from_secs(2), events.next())
            .await
            .expect("an event within 2 s")
            .expect("the stream is open")
            .expect("not a lag");
        assert_eq!(event.params.unwrap()["text"], "c\u{FFFD}");
        // And the connection is still up
        assert!(client.is_alive.load(Ordering::SeqCst));
    }

    /// The URL of a server that answers each command with the frames `answer`
    /// makes of its id and method.
    async fn server_answering(
        answer: impl Fn(u64, &str) -> Vec<String> + Send + 'static,
    ) -> String {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let mut socket = tokio_tungstenite::accept_async(stream).await.unwrap();
            while let Some(Ok(Message::Text(command))) = socket.next().await {
                let command: Value = serde_json::from_str(&command).unwrap();
                let (id, method) = (command["id"].as_u64(), command["method"].as_str());
                for frame in answer(id.unwrap(), method.unwrap()) {
                    socket.send(Message::text(frame)).await.unwrap();
                }
            }
        });
        format!("ws://{address}")
    }

    /// The JSON of an array nested `levels` deep.
    fn nested(levels: usize) -> String {
        "[".repeat(levels) + &"]".repeat(levels)
    }

    /// A reply that cannot be parsed (here, nested too deep) fails its command
    /// at once and says why: it waited for its whole timeout, as if Chrome had
    /// not answered (#5).
    #[tokio::test]
    async fn test_unreadable_reply_fails_its_command_at_once() {
        // Given a server that answers one method with a reply nested 1 000
        // levels deep, the id after it, and any other with a flat one
        let url = server_answering(|id, method| {
            let levels = if method == "DOM.getDocument" { 1000 } else { 1 };
            let tree = nested(levels);
            vec![format!(r#"{{"result":{{"tree":{tree}}},"id":{id}}}"#)]
        })
        .await;
        let client = CdpClient::connect(&url, Duration::from_secs(60))
            .await
            .unwrap();

        // When a command gets the deep one
        let command = client.send_raw_command("DOM.getDocument", serde_json::json!({}));
        let error = timeout(Duration::from_secs(5), command)
            .await
            .expect("an answer long before the 60 s timeout")
            .expect_err("a reply that deep is not read");

        // Then it fails naming the command and the reason
        assert_eq!(
            error.to_string().split(" at line").next(),
            Some("The reply to DOM.getDocument could not be read: recursion limit exceeded")
        );
        assert!(matches!(error, CdpError::UnreadableReply { .. }));
        // And the connection goes on
        client
            .send_raw_command("DOM.enable", serde_json::json!({}))
            .await
            .expect("the flat reply");
    }

    /// A reply and an event nested as deep as Chrome sends them (some 300
    /// levels of JSON) arrive whole: over 127 the command timed out and the
    /// event was lost (#5).
    #[tokio::test]
    async fn test_deep_messages_are_received() {
        // Given a server that answers with an event and a reply 300 levels deep
        let url = server_answering(|id, _| {
            let nodes = nested(298);
            vec![
                format!(r#"{{"method":"DOM.setChildNodes","params":{{"nodes":{nodes}}}}}"#),
                format!(r#"{{"id":{id},"result":{{"nodes":{nodes}}}}}"#),
            ]
        })
        .await;
        let client = CdpClient::connect(&url, Duration::from_secs(5))
            .await
            .unwrap();
        let mut events = client.on_domain("DOM");

        // When a command gets them
        let reply = client
            .send_raw_command("DOM.requestChildNodes", serde_json::json!({"depth": -1}))
            .await;

        // Then both arrive whole
        let reply = reply.expect("the reply should arrive");
        assert_eq!(reply.result.unwrap()["nodes"].to_string(), nested(298));
        let event = timeout(Duration::from_secs(2), events.next())
            .await
            .expect("an event within 2 s")
            .expect("the stream is open")
            .expect("not a lag");
        assert_eq!(event.params.unwrap()["nodes"].to_string(), nested(298));
    }

    /// Dropping every clone of a client ends its connection, and with it the
    /// event streams taken from it: the socket and its reader task stayed for
    /// the life of the process, and Chrome kept the client's sessions (#4).
    #[tokio::test]
    async fn test_dropped_client_closes_its_connection() {
        use tokio::net::TcpListener;
        // Given a client, a clone of it and an event stream, connected to a
        // server that reads until the connection ends
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let mut socket = tokio_tungstenite::accept_async(stream).await.unwrap();
            let mut commands = Vec::new();
            while let Some(Ok(message)) = socket.next().await {
                if let Message::Text(command) = message {
                    commands.push(command.to_string());
                }
            }
            commands
        });
        let client = CdpClient::connect(&format!("ws://{address}"), Duration::from_secs(5))
            .await
            .unwrap();
        let clone = client.clone();
        let mut events = client.on_domain("Page");

        // When one is dropped, Then the connection stays
        drop(client);
        tokio::time::sleep(Duration::from_millis(200)).await;
        assert!(!server.is_finished());

        // When the last one is, right after queueing a command
        clone
            .send_raw_command_no_reply("Page.enable", NoReplyParams {})
            .unwrap();
        drop(clone);

        // Then the command is still written, and the connection ends
        let commands = timeout(Duration::from_secs(2), server)
            .await
            .expect("still open 2 s after the last client was dropped")
            .unwrap();
        assert_eq!(commands.len(), 1);
        assert!(commands[0].contains("Page.enable"));

        // And so does the event stream
        let event = timeout(Duration::from_secs(2), events.next())
            .await
            .expect("the event stream should end with the connection");
        assert!(event.is_none());
    }

    #[tokio::test]
    async fn test_command_timeout_and_cleanup() {
        let (command_tx, _command_rx) = mpsc::unbounded_channel();

        let client = test_client(
            command_tx,
            broadcast::channel(1).0,
            Duration::from_millis(100),
        );

        let result = client
            .send_raw_command("Page.navigate", serde_json::json!({"url": "about:blank"}))
            .await;

        match result {
            Err(CdpError::Timeout { method, .. }) => {
                assert_eq!(method, "Page.navigate");
                println!("✅ Timeout detected successfully");
            }
            other => panic!("❌ Expected Timeout, but got: {:?}", other),
        }

        let pending = client.pending_requests.lock().unwrap();
        assert_eq!(pending.len(), 0, "❌ ID was not removed from HashMap");
        println!("✅ HashMap is clean, no memory leaks");
    }

    /// A command future dropped before its reply (here: polled once under a
    /// zero timeout, as a lost `select!` branch would be) must free its reply
    /// slot, and a reply arriving later must be ignored.
    #[tokio::test]
    async fn test_dropped_command_future_frees_its_slot() {
        let (command_tx, mut command_rx) = mpsc::unbounded_channel();
        let (event_tx, _) = broadcast::channel(1);
        let client = test_client(command_tx, event_tx.clone(), Duration::from_secs(60));

        // Given a command that is written and then abandoned
        let outcome = timeout(
            Duration::ZERO,
            client.send_raw_command("Page.navigate", serde_json::json!({})),
        )
        .await;
        assert!(outcome.is_err(), "the zero timeout should win");

        // Then it reached the writer, and its slot is gone
        let payload = command_rx
            .try_recv()
            .expect("the command should be written");
        let id = serde_json::from_str::<Value>(&payload).unwrap()["id"]
            .as_u64()
            .unwrap();
        assert!(
            client.pending_requests.lock().unwrap().is_empty(),
            "a dropped command future must not leave its sender behind"
        );

        // And its late reply is discarded without error
        let late = WsResponse {
            id: Some(id),
            ..Default::default()
        };
        route_message(late, &client.pending_requests, &event_tx, "{}").unwrap();
        assert!(client.pending_requests.lock().unwrap().is_empty());
    }

    /// The reply slot is also freed when the command never reaches the writer.
    #[tokio::test]
    async fn test_failed_write_frees_its_slot() {
        let (command_tx, command_rx) = mpsc::unbounded_channel();
        drop(command_rx);
        let client = test_client(command_tx, broadcast::channel(1).0, Duration::from_secs(60));

        let result = client
            .send_raw_command("Page.enable", serde_json::json!({}))
            .await;

        assert!(matches!(result, Err(CdpError::InternalError(_))));
        assert!(client.pending_requests.lock().unwrap().is_empty());
    }

    /// A fire-and-forget command is written but never registers a reply slot.
    #[tokio::test]
    async fn test_no_reply_command_is_written_without_a_slot() {
        let (command_tx, mut command_rx) = mpsc::unbounded_channel();
        let client = test_client(command_tx, broadcast::channel(1).0, Duration::from_secs(60));

        client
            .send_raw_command_no_reply("Emulation.clearDeviceMetricsOverride", NoReplyParams {})
            .unwrap();
        client
            .send_raw_command_to_session_no_reply("SESSION-7", "Page.enable", NoReplyParams {})
            .unwrap();

        let first: Value = serde_json::from_str(&command_rx.try_recv().unwrap()).unwrap();
        let second: Value = serde_json::from_str(&command_rx.try_recv().unwrap()).unwrap();
        assert_eq!(first["method"], "Emulation.clearDeviceMetricsOverride");
        assert!(first.get("sessionId").is_none());
        assert_eq!(second["method"], "Page.enable");
        assert_eq!(second["sessionId"], "SESSION-7");
        assert_ne!(first["id"], second["id"], "ids stay unique");
        assert!(client.pending_requests.lock().unwrap().is_empty());
    }

    /// A fire-and-forget command on a dead connection fails fast.
    #[test]
    fn test_no_reply_command_on_dead_connection_is_disconnected() {
        let (command_tx, _command_rx) = mpsc::unbounded_channel();
        let client = test_client(command_tx, broadcast::channel(1).0, Duration::from_secs(1));
        client.is_alive.store(false, Ordering::SeqCst);

        let result = client.send_raw_command_no_reply("Page.enable", NoReplyParams {});

        assert!(matches!(result, Err(CdpError::Disconnected)));
    }

    #[derive(Serialize)]
    struct NoReplyParams {}

    #[tokio::test]
    async fn test_protocol_error_mapping() {
        let (command_tx, _command_rx) = mpsc::unbounded_channel();
        let client = test_client(command_tx, broadcast::channel(1).0, Duration::from_secs(1));

        let client_clone = client.clone();

        let handle = tokio::spawn(async move {
            client_clone
                .send_raw_command("Page.navigate", serde_json::json!({"url": "invalid-url"}))
                .await
        });

        // Simulate server time response
        tokio::time::sleep(Duration::from_millis(10)).await;

        let responder = {
            let mut map = client.pending_requests.lock().unwrap();
            map.remove(&1)
                .expect("The client should have registered request with ID 1")
        };

        // Simulate response with error in Browser
        let error_response = WsResponse {
            id: Some(1),
            error: Some(serde_json::json!({
                "code": -32000,
                "message": "Cannot navigate to invalid URL"
            })),
            ..Default::default()
        };

        responder.send(Ok(error_response)).unwrap();

        // Verify the client mapped the JSON to the CdpError enum
        let result = handle.await.unwrap();
        match result {
            Err(CdpError::ProtocolError { code, message }) => {
                assert_eq!(code, -32000);
                assert_eq!(message, "Cannot navigate to invalid URL");
                println!("✅ Protocol Error mapped correctly");
            }
            other => panic!("❌ Expected ProtocolError, but got: {:?}", other),
        }
    }

    #[tokio::test]
    async fn test_event_broadcasting_and_filtering() {
        let (command_tx, _command_rx) = mpsc::unbounded_channel();
        let (event_tx, _) = broadcast::channel(32);

        let client = test_client(command_tx, event_tx.clone(), Duration::from_secs(1));

        let mut page_events = client.on_domain("Page");

        // Mock a CDP Event
        let mock_event = WsResponse {
            method: Some("Page.loadEventFired".to_string()),
            params: Some(serde_json::json!({
                "timestamp": 12345.678
            })),
            ..Default::default()
        };

        // Simulate the reader task sending the event to the broadcast channel
        let event_to_send = mock_event.clone();
        tokio::spawn(async move {
            // Wait a bit to ensure the subscriber is ready
            tokio::time::sleep(Duration::from_millis(10)).await;
            let _ = event_tx.send(event_to_send);
        });

        // Await the event in our filter
        let received_event = timeout(Duration::from_secs(1), page_events.next())
            .await
            .expect("Timeout waiting for Page event")
            .expect("Stream closed unexpectedly")
            .expect("Failed to receive event from broadcast channel");

        assert_eq!(
            received_event.method.as_deref(),
            Some("Page.loadEventFired")
        );

        let timestamp = received_event
            .params
            .as_ref()
            .and_then(|p| p.get("timestamp"))
            .and_then(|t| t.as_f64());

        assert_eq!(timestamp, Some(12345.678));
        println!("✅ Event correctly filtered and received by domain subscriber");
    }

    /// A subscriber that falls behind the shared event ring must be told, with
    /// a typed `Lagged` carrying how many events it missed, so it can rebuild
    /// whatever cache those events were maintaining.
    #[tokio::test]
    async fn test_broadcast_lagged_error() {
        // Setup with a very small broadcast buffer (only 4 messages allowed)
        let (command_tx, _command_rx) = mpsc::unbounded_channel();
        let (event_tx, _) = broadcast::channel(4);

        let client = test_client(command_tx, event_tx.clone(), Duration::from_secs(1));

        let mut page_events = client.on_domain("Page");

        // Flood the channel with 10 events without reading them.
        // This will exceed the buffer capacity of 4.
        for i in 0..10 {
            let mock_event = WsResponse {
                method: Some("Page.event".to_string()),
                params: Some(serde_json::json!({ "index": i })),
                ..Default::default()
            };
            let _ = event_tx.send(mock_event);
        }

        let result = page_events.next().await;

        match result {
            Some(Err(CdpError::Lagged { skipped })) => {
                assert_eq!(
                    skipped, 6,
                    "10 events sent into a 4-slot ring must report 6 dropped"
                );
            }
            Some(Ok(event)) => {
                panic!(
                    "Expected a Lagged error, but received an event: {:?}",
                    event
                );
            }
            Some(Err(other)) => {
                panic!("Expected CdpError::Lagged, but received {:?}", other);
            }
            None => panic!("Stream closed unexpectedly"),
        }

        // The subscriber must survive the lag and keep forwarding what it did
        // not miss, otherwise there is nothing left to resynchronise from. The
        // channel stays open (the client holds a sender), so read exactly the
        // 4 events still in the ring rather than draining to exhaustion.
        let mut delivered = 0;
        while delivered < 4 {
            match page_events.next().await {
                Some(Ok(_)) => delivered += 1,
                other => panic!("unexpected item while draining: {:?}", other),
            }
        }
        assert_eq!(
            delivered, 4,
            "the 4 events still in the ring must remain readable after a lag"
        );
    }

    #[tokio::test]
    async fn test_connection_drop_during_request() {
        let (command_tx, _command_rx) = mpsc::unbounded_channel();

        let client = test_client(command_tx, broadcast::channel(1).0, Duration::from_secs(5));
        let pending_requests = Arc::clone(&client.pending_requests);

        let client_clone = client.clone();
        let request_handle = tokio::spawn(async move {
            client_clone
                .send_raw_command("Debugger.enable", serde_json::json!({}))
                .await
        });

        // Simulate a sudden disconnection
        tokio::time::sleep(Duration::from_millis(10)).await;
        {
            let mut map = pending_requests.lock().unwrap();
            // Dropping the 'oneshot::Sender' is what happens when we clear the map
            // or the task dies. This sends a 'RecvError' to the 'Receiver'.
            map.clear();
        }
        client.is_alive.store(false, Ordering::SeqCst);

        let result = request_handle.await.unwrap();
        match result {
            Err(CdpError::Disconnected) => {
                println!("✅ Correctly detected disconnection during pending request");
            }
            other => panic!("❌ Expected CdpError::Disconnected, but got: {:?}", other),
        }
    }

    /// Captures the JSON a command puts on the wire, letting the request time
    /// out afterwards (no server is answering).
    async fn capture_sent_payload(
        send: impl FnOnce(CdpClient) -> tokio::task::JoinHandle<CdpResult<WsResponse>>,
    ) -> Value {
        let (command_tx, mut command_rx) = mpsc::unbounded_channel();
        let client = test_client(
            command_tx,
            broadcast::channel(1).0,
            Duration::from_millis(50),
        );

        let handle = send(client);

        let payload = command_rx
            .recv()
            .await
            .expect("the client should have written a command");
        let _ = handle.await;

        serde_json::from_str(&payload).expect("the command must be valid JSON")
    }

    #[tokio::test]
    async fn legacy_command_puts_no_session_id_on_the_wire() {
        let sent = capture_sent_payload(|client| {
            tokio::spawn(async move {
                client
                    .send_raw_command("Page.navigate", serde_json::json!({"url": "about:blank"}))
                    .await
            })
        })
        .await;

        assert_eq!(sent["method"], "Page.navigate");
        assert!(
            sent.get("sessionId").is_none(),
            "connections opened with CdpClient::new must keep the pre-existing wire format, got {sent}",
        );
    }

    #[tokio::test]
    async fn session_command_puts_session_id_on_the_wire() {
        let sent = capture_sent_payload(|client| {
            tokio::spawn(async move {
                client
                    .send_raw_command_to_session(
                        "SESSION-42",
                        "Page.navigate",
                        serde_json::json!({"url": "about:blank"}),
                    )
                    .await
            })
        })
        .await;

        assert_eq!(sent["method"], "Page.navigate");
        assert_eq!(sent["sessionId"], "SESSION-42");
    }

    #[tokio::test]
    async fn ids_stay_unique_across_sessions() {
        // A single pending-request map is shared by every tab, so the id
        // counter must not restart per session or responses would be
        // delivered to the wrong caller.
        let (command_tx, mut command_rx) = mpsc::unbounded_channel();
        let client = test_client(
            command_tx,
            broadcast::channel(1).0,
            Duration::from_millis(50),
        );

        for session in ["SESSION-A", "SESSION-B", "SESSION-A"] {
            let client = client.clone();
            let session = session.to_string();
            tokio::spawn(async move {
                client
                    .send_raw_command_to_session(&session, "Runtime.enable", serde_json::json!({}))
                    .await
            });
        }

        let mut ids = Vec::new();
        for _ in 0..3 {
            let payload = command_rx.recv().await.expect("command should be written");
            let sent: Value = serde_json::from_str(&payload).unwrap();
            ids.push(sent["id"].as_u64().expect("id must be a number"));
        }

        ids.sort_unstable();
        ids.dedup();
        assert_eq!(ids.len(), 3, "each command must get a distinct id");
    }

    #[test]
    fn effective_capacity_clamps_zero_to_one() {
        assert_eq!(effective_capacity(0), 1, "a zero ring would panic tokio");
        assert_eq!(effective_capacity(1), 1);
        assert_eq!(effective_capacity(128), 128);
    }

    #[test]
    fn default_event_capacity_is_roomier_than_a_single_page_would_need() {
        // The ring is shared by every tab and domain of a connection. The old
        // hardcoded 128 was sized for one page and overran as soon as a session
        // drove several tabs, dropping events with no way to recover them.
        const {
            assert!(
                EVENT_CHANNEL_CAPACITY >= 1024,
                "EVENT_CHANNEL_CAPACITY is too small for a multi-tab connection"
            );
        };
    }

    /// The typed lag signal is what a consumer keys its resynchronisation on,
    /// so the error must keep carrying the number of dropped events.
    #[test]
    fn lagged_error_carries_the_dropped_event_count() {
        let err = CdpError::Lagged { skipped: 7 };
        assert!(
            err.to_string().contains('7'),
            "the count must survive Display, got: {err}"
        );
        match err {
            CdpError::Lagged { skipped } => assert_eq!(skipped, 7),
            other => panic!("expected Lagged, got {other:?}"),
        }
    }
}
