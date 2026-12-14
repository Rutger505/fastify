//! Chromecast (Google Cast) devices as Spotify Connect devices: a minimal CASTV2 sender that
//! starts Spotify's receiver app on the device and logs it in to the account.
//!
//! Flow (as spotcast, spotifast and spotatui do it):
//! 1. TLS to host:port (8009 for a speaker, other ports for groups), any certificate (the
//!    device's own, self-signed).
//! 2. CONNECT to `receiver-0`, LAUNCH app `CC32E753`, wait for a RECEIVER_STATUS with its
//!    transportId. PINGs are answered with PONG all along.
//! 3. CONNECT to the transport, `getInfo` -> `clientID` (+ maybe `deviceID`).
//! 4. Token for that client + device: spclient POST `/device-auth/v1/refresh`.
//! 5. `addUser` with the token -> the device joins the Connect cluster as `deviceID`.
//!
//! getInfo names the account already signed in on the receiver (`activeUser`). Another account
//! there means someone else is using it: without `take_over` the handshake stops before
//! addUser ([Login::InUse]) so the user can confirm first.
//!
//! The protocol part ([handshake]) runs on any stream, so tests drive it with a fake receiver.
//! Tokens are never logged.

use std::future::Future;
use std::sync::Arc;
use std::time::Duration;

use bytes::{Buf, BytesMut};
use http::{HeaderMap, HeaderValue, Method, header};
use librespot_core::{Session, spclient::RequestOptions};
use md5::{Digest, Md5};
use rustls::client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier};
use rustls::crypto::CryptoProvider;
use rustls::pki_types::{CertificateDer, ServerName, UnixTime};
use rustls::{DigitallySignedStruct, SignatureScheme};
use serde_json::{Value, json};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::net::TcpStream;
use tokio_rustls::TlsConnector;

use crate::CoreError;

/// Spotify's Cast receiver app.
const SPOTIFY_APP: &str = "CC32E753";
const SENDER: &str = "sender-0";
const PLATFORM: &str = "receiver-0";
const NS_CONNECTION: &str = "urn:x-cast:com.google.cast.tp.connection";
const NS_HEARTBEAT: &str = "urn:x-cast:com.google.cast.tp.heartbeat";
const NS_RECEIVER: &str = "urn:x-cast:com.google.cast.receiver";
const NS_SPOTIFY: &str = "urn:x-cast:com.spotify.chromecast.secure.v1";
/// Cast messages are at most 64 KiB.
const MAX_FRAME: usize = 64 * 1024;

/// Whole cast_connect: TCP + TLS + handshake incl. the token request and one retry.
const TOTAL_TIMEOUT: Duration = Duration::from_secs(25);
const CONNECT_TIMEOUT: Duration = Duration::from_secs(5);
/// Starting the receiver app takes a few seconds; a group once took over 10 s (spotifast).
const LAUNCH_TIMEOUT: Duration = Duration::from_secs(18);
const REPLY_TIMEOUT: Duration = Duration::from_secs(10);
const TOKEN_TIMEOUT: Duration = Duration::from_secs(10);
/// Own PING interval while the handshake runs.
const PING_EVERY: Duration = Duration::from_secs(5);

/// Spotify Connect device id of a Cast device: md5 hex of its friendly name (spotcast).
pub fn device_id(friendly_name: &str) -> String {
    hex::encode(Md5::digest(friendly_name.as_bytes()))
}

/// Handshake outcome.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Login {
    /// Logged in; the Connect device id.
    LoggedIn(String),
    /// Another account (username) is signed in on the receiver and take_over was false: nothing
    /// was sent to it after getInfo.
    InUse(String),
}

/// Connect to the Cast device at host:port, start Spotify on it and log it in, unless another
/// account uses it and `take_over` is false.
pub async fn connect(
    session: &Session,
    host: &str,
    port: u16,
    name: &str,
    is_group: bool,
    take_over: bool,
) -> Result<Login, CoreError> {
    log::info!("cast {name:?}: connecting to {host}:{port} (group {is_group}, take over {take_over})");
    let own_user = session.username();
    let attempt = async {
        let stream = open_tls(host, port).await?;
        handshake(stream, name, is_group, &own_user, take_over, |client_id, device_id| async move {
            device_token(session, &client_id, &device_id).await.map(|t| t.access_token)
        })
        .await
    };
    let result = match tokio::time::timeout(TOTAL_TIMEOUT, attempt).await {
        Ok(r) => r,
        Err(_) => Err(CoreError::Network { msg: format!("Cast device {name} ({host}:{port}): no result within {}s", TOTAL_TIMEOUT.as_secs()) }),
    };
    match &result {
        Ok(Login::LoggedIn(id)) => log::info!("cast {name:?}: Spotify logged in, Connect device id {id}"),
        Ok(Login::InUse(user)) => log::info!("cast {name:?}: in use by {user}, not logged in (needs confirmation)"),
        Err(e) => log::warn!("cast {name:?} ({host}:{port}): failed: {e}"),
    }
    result
}

/// Diagnostics only: which apps run on the Cast device now (no LAUNCH, no login). For the log
/// when a cast device leaves Connect: did Spotify's receiver quit, or only its Connect login?
pub async fn status(host: &str, port: u16, name: &str) -> Result<String, CoreError> {
    let attempt = async {
        let mut ch = Channel::new(open_tls(host, port).await?, name);
        ch.send(PLATFORM, NS_CONNECTION, &json!({ "type": "CONNECT" })).await?;
        ch.send(PLATFORM, NS_RECEIVER, &json!({ "type": "GET_STATUS", "requestId": 1 })).await?;
        let status = ch
            .wait(NS_RECEIVER, "GET_STATUS", REPLY_TIMEOUT, |m| match m["type"].as_str() {
                Some("RECEIVER_STATUS") => Pick::Done(describe_status(m)),
                _ => Pick::Wait,
            })
            .await;
        ch.close().await;
        status
    };
    let result = match tokio::time::timeout(CONNECT_TIMEOUT + REPLY_TIMEOUT, attempt).await {
        Ok(r) => r,
        Err(_) => Err(CoreError::Network { msg: format!("Cast device {name} ({host}:{port}): no status") }),
    };
    match &result {
        Ok(st) => log::info!("cast {name:?}: receiver status now: {st}"),
        Err(e) => log::warn!("cast {name:?} ({host}:{port}): status failed: {e}"),
    }
    result
}

async fn open_tls(host: &str, port: u16) -> Result<tokio_rustls::client::TlsStream<TcpStream>, CoreError> {
    let net = |msg: String| CoreError::Network { msg };
    let tcp = tokio::time::timeout(CONNECT_TIMEOUT, TcpStream::connect((host, port)))
        .await
        .map_err(|_| net(format!("Cast device {host}:{port}: TCP connect timed out")))?
        .map_err(|e| net(format!("Cast device {host}:{port}: {e}")))?;
    let _ = tcp.set_nodelay(true);
    let provider = Arc::new(rustls::crypto::ring::default_provider());
    let config = rustls::ClientConfig::builder_with_provider(provider.clone())
        .with_safe_default_protocol_versions()
        .map_err(CoreError::other)?
        .dangerous()
        .with_custom_certificate_verifier(Arc::new(AnyCertificate(provider)))
        .with_no_client_auth();
    let server_name = ServerName::try_from(host.to_owned())
        .map_err(|e| CoreError::other(format!("Cast device host {host:?}: {e}")))?;
    let tls = tokio::time::timeout(CONNECT_TIMEOUT, TlsConnector::from(Arc::new(config)).connect(server_name, tcp))
        .await
        .map_err(|_| net(format!("Cast device {host}:{port}: TLS handshake timed out")))?
        .map_err(|e| net(format!("Cast device {host}:{port}: TLS handshake: {e}")))?;
    log::info!("cast {host}:{port}: TLS connected");
    Ok(tls)
}

/// Accepts any certificate: a Cast device's certificate is its own, no trust store holds it.
/// Handshake signatures are still checked.
#[derive(Debug)]
struct AnyCertificate(Arc<CryptoProvider>);

impl ServerCertVerifier for AnyCertificate {
    fn verify_server_cert(
        &self,
        _: &CertificateDer<'_>,
        _: &[CertificateDer<'_>],
        _: &ServerName<'_>,
        _: &[u8],
        _: UnixTime,
    ) -> Result<ServerCertVerified, rustls::Error> {
        Ok(ServerCertVerified::assertion())
    }

    fn verify_tls12_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        rustls::crypto::verify_tls12_signature(message, cert, dss, &self.0.signature_verification_algorithms)
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        rustls::crypto::verify_tls13_signature(message, cert, dss, &self.0.signature_verification_algorithms)
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        self.0.signature_verification_algorithms.supported_schemes()
    }
}

/// device-auth reply, token kept out of Debug.
pub struct DeviceToken {
    pub access_token: String,
    /// The whole reply with `accessToken` replaced by `<N chars>`; for the probe.
    pub redacted: Value,
}

/// Token for the receiver's client id, bound to device_id: spclient POST
/// `/device-auth/v1/refresh`, JSON body labelled text/plain like Spotify's web player sends it.
pub async fn device_token(session: &Session, client_id: &str, device_id: &str) -> Result<DeviceToken, CoreError> {
    let body = serde_json::to_vec(&json!({ "clientId": client_id, "deviceId": device_id })).map_err(CoreError::other)?;
    let mut headers = HeaderMap::new();
    headers.insert(header::CONTENT_TYPE, HeaderValue::from_static("text/plain;charset=UTF-8"));
    let spclient = session.spclient();
    // Non-idempotent: a retry after a lost reply would mint a second token.
    let options = RequestOptions::once();
    let request = spclient.request_with_options(
        &Method::POST,
        "/device-auth/v1/refresh",
        Some(headers),
        Some(&body),
        &options,
    );
    let bytes = tokio::time::timeout(TOKEN_TIMEOUT, request)
        .await
        .map_err(|_| CoreError::Network { msg: "device-auth/v1/refresh timed out".into() })?
        .map_err(|e| {
            let e = CoreError::from(e);
            log::warn!("cast: device-auth for client {client_id} device {device_id} failed: {e}");
            e
        })?;
    let mut reply: Value = serde_json::from_slice(&bytes)
        .map_err(|e| CoreError::other(format!("device-auth reply not JSON ({e}), {} bytes", bytes.len())))?;
    let Some(access_token) = reply["accessToken"].as_str().map(str::to_owned) else {
        let keys: Vec<&str> = reply.as_object().map(|o| o.keys().map(String::as_str).collect()).unwrap_or_default();
        return Err(CoreError::other(format!("device-auth reply has no accessToken (keys {keys:?})")));
    };
    reply["accessToken"] = Value::String(format!("<{} chars>", access_token.len()));
    log::info!("cast: device-auth token for client {client_id} device {device_id} ok");
    Ok(DeviceToken { access_token, redacted: reply })
}

/// One CASTV2 message with a UTF-8 payload (binary payloads decode to `payload: None`).
#[derive(Debug, Default, Clone, PartialEq)]
struct CastMessage {
    source: String,
    destination: String,
    namespace: String,
    payload: Option<String>,
}

impl CastMessage {
    /// CastMessage protobuf: 1 protocol_version = CASTV2_1_0 (0), 2 source_id,
    /// 3 destination_id, 4 namespace, 5 payload_type = STRING (0), 6 payload_utf8.
    fn encode(&self) -> Vec<u8> {
        let mut out = Vec::with_capacity(64 + self.payload.as_ref().map_or(0, String::len));
        put_varint_field(&mut out, 1, 0);
        put_bytes_field(&mut out, 2, self.source.as_bytes());
        put_bytes_field(&mut out, 3, self.destination.as_bytes());
        put_bytes_field(&mut out, 4, self.namespace.as_bytes());
        put_varint_field(&mut out, 5, 0);
        put_bytes_field(&mut out, 6, self.payload.as_deref().unwrap_or_default().as_bytes());
        out
    }

    fn decode(mut bytes: &[u8]) -> Option<Self> {
        let mut m = Self::default();
        while !bytes.is_empty() {
            let key = take_varint(&mut bytes)?;
            match key & 7 {
                0 => {
                    take_varint(&mut bytes)?;
                }
                1 => bytes = bytes.get(8..)?,
                5 => bytes = bytes.get(4..)?,
                2 => {
                    let len = usize::try_from(take_varint(&mut bytes)?).ok()?;
                    let value = bytes.get(..len)?;
                    bytes = &bytes[len..];
                    let text = || String::from_utf8(value.to_vec()).ok();
                    match key >> 3 {
                        2 => m.source = text()?,
                        3 => m.destination = text()?,
                        4 => m.namespace = text()?,
                        6 => m.payload = Some(text()?),
                        _ => {} // 7 payload_binary and unknown fields
                    }
                }
                _ => return None,
            }
        }
        Some(m)
    }
}

fn put_varint(out: &mut Vec<u8>, mut v: u64) {
    while v >= 0x80 {
        out.push((v as u8) | 0x80);
        v >>= 7;
    }
    out.push(v as u8);
}

fn put_varint_field(out: &mut Vec<u8>, field: u64, v: u64) {
    put_varint(out, field << 3);
    put_varint(out, v);
}

fn put_bytes_field(out: &mut Vec<u8>, field: u64, v: &[u8]) {
    put_varint(out, field << 3 | 2);
    put_varint(out, v.len() as u64);
    out.extend_from_slice(v);
}

fn take_varint(bytes: &mut &[u8]) -> Option<u64> {
    let mut v = 0u64;
    for shift in (0..64).step_by(7) {
        let (&b, rest) = bytes.split_first()?;
        *bytes = rest;
        v |= u64::from(b & 0x7f) << shift;
        if b & 0x80 == 0 {
            return Some(v);
        }
    }
    None
}

/// Outcome of a receiver reply check: keep waiting, done, or failed.
enum Pick<T> {
    Wait,
    Done(T),
    Fail(CoreError),
}

/// A CASTV2 connection: framed sends, a cancel-safe read buffer, heartbeats.
struct Channel<S> {
    stream: S,
    buf: BytesMut,
    name: String,
    ping: tokio::time::Interval,
}

impl<S: AsyncRead + AsyncWrite + Unpin> Channel<S> {
    fn new(stream: S, name: &str) -> Self {
        let mut ping = tokio::time::interval_at(tokio::time::Instant::now() + PING_EVERY, PING_EVERY);
        ping.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        Self { stream, buf: BytesMut::with_capacity(4096), name: name.to_owned(), ping }
    }

    async fn send(&mut self, destination: &str, namespace: &str, payload: &Value) -> Result<(), CoreError> {
        let frame = CastMessage {
            source: SENDER.into(),
            destination: destination.into(),
            namespace: namespace.into(),
            payload: Some(payload.to_string()),
        }
        .encode();
        log::debug!("cast {:?}: -> {destination} {namespace} {}", self.name, payload["type"].as_str().unwrap_or("?"));
        let mut out = Vec::with_capacity(4 + frame.len());
        out.extend_from_slice(&(frame.len() as u32).to_be_bytes());
        out.extend_from_slice(&frame);
        self.stream.write_all(&out).await.map_err(|e| self.io_err("send", e))?;
        self.stream.flush().await.map_err(|e| self.io_err("send", e))
    }

    fn io_err(&self, what: &str, e: std::io::Error) -> CoreError {
        CoreError::Network { msg: format!("Cast device {}: {what}: {e}", self.name) }
    }

    /// A complete frame from the buffer, if there is one.
    fn take_frame(&mut self) -> Result<Option<CastMessage>, CoreError> {
        if self.buf.len() < 4 {
            return Ok(None);
        }
        let len = u32::from_be_bytes(self.buf[..4].try_into().unwrap()) as usize;
        if len > MAX_FRAME {
            return Err(CoreError::other(format!("Cast device {}: oversized message ({len} bytes)", self.name)));
        }
        if self.buf.len() < 4 + len {
            return Ok(None);
        }
        self.buf.advance(4);
        let frame = self.buf.split_to(len);
        CastMessage::decode(&frame)
            .map(Some)
            .ok_or_else(|| CoreError::other(format!("Cast device {}: malformed message", self.name)))
    }

    /// Next message that isn't a heartbeat. Answers PINGs, sends own PINGs every PING_EVERY.
    async fn receive(&mut self) -> Result<CastMessage, CoreError> {
        loop {
            while let Some(m) = self.take_frame()? {
                if m.namespace != NS_HEARTBEAT {
                    return Ok(m);
                }
                let kind = m.payload.as_deref().and_then(|p| serde_json::from_str::<Value>(p).ok());
                let kind = kind.as_ref().and_then(|v| v["type"].as_str()).unwrap_or("?");
                log::debug!("cast {:?}: <- {} heartbeat {kind}", self.name, m.source);
                if kind == "PING" {
                    self.send(&m.source, NS_HEARTBEAT, &json!({ "type": "PONG" })).await?;
                }
            }
            tokio::select! {
                // read_buf is cancel safe: a ping tick never loses partial frames.
                n = self.stream.read_buf(&mut self.buf) => {
                    let n = n.map_err(|e| self.io_err("receive", e))?;
                    if n == 0 {
                        return Err(CoreError::Network { msg: format!("Cast device {}: connection closed", self.name) });
                    }
                }
                _ = self.ping.tick() => {
                    self.send(PLATFORM, NS_HEARTBEAT, &json!({ "type": "PING" })).await?;
                }
            }
        }
    }

    /// Reads until `pick` decides on a JSON message on `namespace`, within `timeout`.
    async fn wait<T>(
        &mut self,
        namespace: &str,
        what: &str,
        timeout: Duration,
        mut pick: impl FnMut(&Value) -> Pick<T>,
    ) -> Result<T, CoreError> {
        let name = self.name.clone();
        let fut = async {
            loop {
                let m = self.receive().await?;
                let json = m.payload.as_deref().and_then(|p| serde_json::from_str::<Value>(p).ok());
                let kind = json.as_ref().and_then(|v| v["type"].as_str()).unwrap_or("?").to_owned();
                if m.namespace != namespace {
                    log::debug!("cast {name:?}: <- {} {} {kind} (ignored, waiting for {what})", m.source, m.namespace);
                    continue;
                }
                let Some(json) = json else {
                    log::debug!("cast {name:?}: <- {} {} non-JSON payload (ignored)", m.source, m.namespace);
                    continue;
                };
                log::debug!("cast {name:?}: <- {} {} {kind}", m.source, m.namespace);
                match pick(&json) {
                    Pick::Wait => log::debug!("cast {name:?}: {kind} is not the {what} reply, waiting"),
                    Pick::Done(t) => return Ok(t),
                    Pick::Fail(e) => return Err(e),
                }
            }
        };
        tokio::time::timeout(timeout, fut).await.map_err(|_| CoreError::Network {
            msg: format!("Cast device {name}: no {what} reply within {}s", timeout.as_secs()),
        })?
    }

    async fn close(mut self) {
        if let Err(e) = self.stream.shutdown().await {
            log::debug!("cast {:?}: shutdown: {e}", self.name);
        }
    }
}

/// Running apps of a RECEIVER_STATUS for the log: `<appId> <displayName> "<statusText>"`, or idle.
fn describe_status(status: &Value) -> String {
    let apps: Vec<String> = status["status"]["applications"]
        .as_array()
        .map(|a| {
            a.iter()
                .map(|app| {
                    format!(
                        "{} {} {:?}",
                        app["appId"].as_str().unwrap_or("?"),
                        app["displayName"].as_str().unwrap_or("?"),
                        app["statusText"].as_str().unwrap_or("")
                    )
                })
                .collect()
        })
        .unwrap_or_default();
    if apps.is_empty() { "no app running".into() } else { apps.join(", ") }
}

fn spotify_transport(status: &Value) -> Option<String> {
    status["status"]["applications"]
        .as_array()?
        .iter()
        .find(|app| app["appId"] == SPOTIFY_APP)?["transportId"]
        .as_str()
        .map(str::to_owned)
}

/// The non-secret parts of a getInfoResponse payload (never `publicKey` or tokens).
struct Info {
    client_id: String,
    device_id: String,
    /// Username signed in on the receiver; None when empty or missing.
    active_user: Option<String>,
    status: String,
    model: String,
    version: String,
    /// All payload keys, for the debug log (which fields this receiver sends).
    fields: Vec<String>,
}

impl Info {
    fn parse(p: &Value, fallback_id: &str) -> Self {
        let text = |k: &str| p[k].as_str().map(str::trim).filter(|s| !s.is_empty()).map(str::to_owned);
        Info {
            client_id: text("clientID").unwrap_or_default(),
            device_id: text("deviceID").unwrap_or_else(|| fallback_id.to_owned()),
            active_user: text("activeUser"),
            status: format!(
                "{} {}",
                p["status"].as_i64().map_or("?".into(), |s| s.to_string()),
                text("statusString").unwrap_or_default()
            ),
            model: text("modelDisplayName").unwrap_or_default(),
            version: text("version").or_else(|| text("libraryVersion")).unwrap_or_default(),
            fields: p.as_object().map(|o| o.keys().cloned().collect()).unwrap_or_default(),
        }
    }
}

/// `addUser` refused; retried once on 409 / ERROR-CANNOT-LOAD (right after an earlier sign-in,
/// spotifast saw the second attempt succeed every time).
struct Refused {
    retry: bool,
    error: CoreError,
}

/// The CASTV2 + Spotify receiver handshake on an open stream (TLS in production). `token`
/// gets (clientID, deviceID) and returns an access token for them. `own_user` = our username:
/// a different `activeUser` in getInfo stops before addUser unless `take_over`.
pub(crate) async fn handshake<S, F, Fut>(
    stream: S,
    name: &str,
    is_group: bool,
    own_user: &str,
    take_over: bool,
    token: F,
) -> Result<Login, CoreError>
where
    S: AsyncRead + AsyncWrite + Unpin,
    F: FnMut(String, String) -> Fut,
    Fut: Future<Output = Result<String, CoreError>>,
{
    let mut ch = Channel::new(stream, name);
    ch.send(PLATFORM, NS_CONNECTION, &json!({ "type": "CONNECT" })).await?;
    // Status first: LAUNCH may restart a running Spotify receiver, which would drop whoever
    // uses it before getInfo can tell us about them.
    ch.send(PLATFORM, NS_RECEIVER, &json!({ "type": "GET_STATUS", "requestId": 1 })).await?;
    let status = ch
        .wait(NS_RECEIVER, "GET_STATUS", REPLY_TIMEOUT, |m| match m["type"].as_str() {
            Some("RECEIVER_STATUS") => Pick::Done(m.clone()),
            _ => Pick::Wait,
        })
        .await?;
    log::info!("cast {name:?}: receiver status: {}", describe_status(&status));
    if let Some(transport) = spotify_transport(&status) {
        log::info!("cast {name:?}: Spotify receiver already running, transport {transport} (not relaunched)");
        return finish(ch, transport, name, is_group, own_user, take_over, token).await;
    }
    ch.send(PLATFORM, NS_RECEIVER, &json!({ "type": "LAUNCH", "appId": SPOTIFY_APP, "requestId": 2 })).await?;
    let transport = ch
        .wait(NS_RECEIVER, "LAUNCH", LAUNCH_TIMEOUT, |m| match m["type"].as_str() {
            Some(t @ ("LAUNCH_ERROR" | "INVALID_REQUEST")) => Pick::Fail(CoreError::other(format!(
                "Cast device {name} could not start Spotify: {t} {}",
                m["reason"].as_str().unwrap_or("(no reason)")
            ))),
            Some("RECEIVER_STATUS") => spotify_transport(m).map_or(Pick::Wait, Pick::Done),
            _ => Pick::Wait,
        })
        .await?;
    log::info!("cast {name:?}: Spotify receiver running, transport {transport}");
    finish(ch, transport, name, is_group, own_user, take_over, token).await
}

/// After the receiver runs: CONNECT to its transport, then getInfo/token/addUser (one retry).
async fn finish<S, F, Fut>(
    mut ch: Channel<S>,
    transport: String,
    name: &str,
    is_group: bool,
    own_user: &str,
    take_over: bool,
    mut token: F,
) -> Result<Login, CoreError>
where
    S: AsyncRead + AsyncWrite + Unpin,
    F: FnMut(String, String) -> Fut,
    Fut: Future<Output = Result<String, CoreError>>,
{
    if let Err(e) = ch.send(&transport, NS_CONNECTION, &json!({ "type": "CONNECT" })).await {
        ch.close().await;
        return Err(e);
    }

    let fallback_id = device_id(name);
    let mut attempt = 0;
    let result = loop {
        attempt += 1;
        match login(&mut ch, &transport, name, is_group, &fallback_id, own_user, take_over, &mut token).await {
            Ok(id) => break Ok(id),
            Err(Refused { retry: true, error }) if attempt == 1 => {
                log::info!("cast {name:?}: addUser refused ({error}), retrying getInfo/token/addUser once");
            }
            Err(Refused { error, .. }) => break Err(error),
        }
    };
    ch.close().await;
    result
}

async fn login<S, F, Fut>(
    ch: &mut Channel<S>,
    transport: &str,
    name: &str,
    is_group: bool,
    fallback_id: &str,
    own_user: &str,
    take_over: bool,
    token: &mut F,
) -> Result<Login, Refused>
where
    S: AsyncRead + AsyncWrite + Unpin,
    F: FnMut(String, String) -> Fut,
    Fut: Future<Output = Result<String, CoreError>>,
{
    let fail = |error| Refused { retry: false, error };
    // spotcast, spotifast and spotatui all send deviceAPI_isGroup false, groups included
    // ("groups accept false too"); is_group only goes to the log.
    let get_info = json!({
        "type": "getInfo",
        "payload": { "remoteName": name, "deviceID": fallback_id, "deviceAPI_isGroup": false },
    });
    ch.send(transport, NS_SPOTIFY, &get_info).await.map_err(fail)?;
    let info = ch
        .wait(NS_SPOTIFY, "getInfo", REPLY_TIMEOUT, |m| match m["type"].as_str() {
            Some("getInfoResponse") => {
                let p = &m["payload"];
                match p["clientID"].as_str() {
                    Some(_) => Pick::Done(Info::parse(p, fallback_id)),
                    None => Pick::Fail(CoreError::other(format!("Cast device {name}: getInfoResponse without clientID"))),
                }
            }
            _ => Pick::Wait,
        })
        .await
        .map_err(fail)?;
    log::info!(
        "cast {name:?}: getInfo -> client {}, device {} (group {is_group}), active user {}, status {}, model {:?}, version {:?}",
        info.client_id,
        info.device_id,
        info.active_user.as_deref().unwrap_or("none"),
        info.status,
        info.model,
        info.version,
    );
    log::debug!("cast {name:?}: getInfo fields {:?}", info.fields);
    match info.active_user.as_deref() {
        Some(user) if user != own_user && !take_over => {
            log::debug!("cast {name:?}: active user {user} is not us ({own_user}), stopping before addUser");
            return Ok(Login::InUse(user.to_owned()));
        }
        Some(user) if user != own_user => {
            log::info!("cast {name:?}: taking over from {user} (confirmed)");
        }
        Some(_) => log::debug!("cast {name:?}: already signed in with our account, logging in again"),
        None => log::debug!("cast {name:?}: no active user, logging in"),
    }
    let Info { client_id, device_id, .. } = info;

    let access_token = token(client_id, device_id.clone()).await.map_err(fail)?;
    let add_user = json!({ "type": "addUser", "payload": { "blob": access_token, "tokenType": "accesstoken" } });
    ch.send(transport, NS_SPOTIFY, &add_user).await.map_err(fail)?;
    log::info!("cast {name:?}: addUser sent");
    let refused = ch
        .wait(NS_SPOTIFY, "addUser", REPLY_TIMEOUT, |m| match m["type"].as_str() {
            Some("addUserResponse") => Pick::Done(None),
            Some("addUserError") => {
                let p = &m["payload"];
                let status = p["status"].as_i64();
                let status_string = p["statusString"].as_str().unwrap_or("");
                let retry = status == Some(409) || status_string == "ERROR-CANNOT-LOAD";
                let msg = format!(
                    "Cast device {name}: addUser refused: status {} {status_string} spotifyError {}",
                    status.map_or("?".into(), |s| s.to_string()),
                    p["spotifyError"]
                );
                Pick::Done(Some(Refused { retry, error: CoreError::other(msg) }))
            }
            _ => Pick::Wait,
        })
        .await
        .map_err(fail)?;
    match refused {
        None => Ok(Login::LoggedIn(device_id)),
        Some(r) => {
            log::warn!("cast {name:?}: {}", r.error);
            Err(r)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;
    use tokio::io::DuplexStream;

    #[test]
    fn frame_roundtrip() {
        let m = CastMessage {
            source: SENDER.into(),
            destination: PLATFORM.into(),
            namespace: NS_RECEIVER.into(),
            payload: Some(json!({ "type": "GET_STATUS", "requestId": 1, "x": "y".repeat(300) }).to_string()),
        };
        let bytes = m.encode();
        // protocol_version 0, then source_id "sender-0".
        assert_eq!(&bytes[..4], &[0x08, 0x00, 0x12, 0x08]);
        assert_eq!(CastMessage::decode(&bytes), Some(m.clone()));
        assert_eq!(CastMessage::decode(&bytes[..bytes.len() - 1]), None);
    }

    #[test]
    fn device_id_is_md5_of_name() {
        assert_eq!(device_id("Test"), "0cbc6611f5540bd0809a388dc95a615b");
    }

    #[test]
    fn transport_from_status() {
        let status = json!({ "type": "RECEIVER_STATUS", "status": { "applications": [
            { "appId": "E8C28D3C", "transportId": "backdrop" },
            { "appId": SPOTIFY_APP, "transportId": "web-5" },
        ] } });
        assert_eq!(spotify_transport(&status).as_deref(), Some("web-5"));
        assert_eq!(spotify_transport(&json!({ "type": "RECEIVER_STATUS", "status": {} })), None);
    }

    async fn read_msg(s: &mut DuplexStream) -> Option<CastMessage> {
        let mut len = [0u8; 4];
        s.read_exact(&mut len).await.ok()?;
        let mut frame = vec![0u8; u32::from_be_bytes(len) as usize];
        s.read_exact(&mut frame).await.ok()?;
        Some(CastMessage::decode(&frame).expect("decodable"))
    }

    async fn write_msg(s: &mut DuplexStream, source: &str, namespace: &str, payload: Value) {
        let frame = CastMessage { source: source.into(), destination: SENDER.into(), namespace: namespace.into(), payload: Some(payload.to_string()) }.encode();
        s.write_all(&(frame.len() as u32).to_be_bytes()).await.unwrap();
        s.write_all(&frame).await.unwrap();
    }

    /// Fake Cast receiver: records (destination, namespace, payload) of everything the sender
    /// sends; `add_user` = addUser replies in order (last one repeats).
    async fn fake_receiver(
        mut s: DuplexStream,
        add_user: Vec<Value>,
        active_user: &str,
        spotify_running: bool,
    ) -> Vec<(String, String, Value)> {
        let mut seen = vec![];
        let mut add_users = 0;
        while let Some(m) = read_msg(&mut s).await {
            assert_eq!(m.source, SENDER);
            let p: Value = serde_json::from_str(m.payload.as_deref().unwrap()).unwrap();
            seen.push((m.destination.clone(), m.namespace.clone(), p.clone()));
            match p["type"].as_str().unwrap() {
                "GET_STATUS" => {
                    let app = if spotify_running { SPOTIFY_APP } else { "E8C28D3C" };
                    let transport = if spotify_running { "web-7" } else { "backdrop" };
                    write_msg(&mut s, PLATFORM, NS_RECEIVER, json!({ "type": "RECEIVER_STATUS", "requestId": 1,
                        "status": { "applications": [{ "appId": app, "displayName": "X", "transportId": transport }] } })).await;
                }
                "LAUNCH" => {
                    // Heartbeat, a status without Spotify, junk on another namespace, then Spotify.
                    write_msg(&mut s, PLATFORM, NS_HEARTBEAT, json!({ "type": "PING" })).await;
                    write_msg(&mut s, PLATFORM, NS_RECEIVER, json!({ "type": "RECEIVER_STATUS", "requestId": 0,
                        "status": { "applications": [{ "appId": "E8C28D3C", "transportId": "backdrop" }] } })).await;
                    write_msg(&mut s, PLATFORM, "urn:x-cast:com.google.cast.media", json!({ "type": "MEDIA_STATUS" })).await;
                    write_msg(&mut s, PLATFORM, NS_RECEIVER, json!({ "type": "RECEIVER_STATUS", "requestId": 1,
                        "status": { "applications": [{ "appId": SPOTIFY_APP, "transportId": "web-7" }] } })).await;
                    assert!(!spotify_running, "LAUNCH while Spotify runs");
                }
                "getInfo" => {
                    write_msg(&mut s, "web-7", NS_SPOTIFY, json!({ "type": "getInfoResponse",
                        "payload": { "clientID": "client-1", "deviceID": "dev-from-receiver", "tokenType": "accesstoken",
                            "activeUser": active_user, "publicKey": "secret-ish" } })).await;
                }
                "addUser" => {
                    let reply = add_user[add_users.min(add_user.len() - 1)].clone();
                    add_users += 1;
                    write_msg(&mut s, "web-7", NS_SPOTIFY, reply).await;
                }
                _ => {}
            }
        }
        seen
    }

    type Run = (Result<Login, CoreError>, Vec<(String, String, Value)>, Vec<(String, String)>);

    async fn run(add_user: Vec<Value>) -> Run {
        run_as(add_user, "", false, false).await
    }

    /// `active_user` = getInfo's activeUser ("" = nobody); we are "me".
    async fn run_as(add_user: Vec<Value>, active_user: &'static str, take_over: bool, spotify_running: bool) -> Run {
        let (ours, theirs) = tokio::io::duplex(64 * 1024);
        let receiver = tokio::spawn(fake_receiver(theirs, add_user, active_user, spotify_running));
        let calls = Mutex::new(vec![]);
        let result = handshake(ours, "Living Room", false, "me", take_over, |client, device| {
            calls.lock().unwrap().push((client, device));
            let n = calls.lock().unwrap().len();
            async move { Ok(format!("token-{n}")) }
        })
        .await;
        let seen = receiver.await.unwrap();
        (result, seen, calls.into_inner().unwrap())
    }

    fn expected_start() -> Vec<(String, String, Value)> {
        vec![
            (PLATFORM.into(), NS_CONNECTION.into(), json!({ "type": "CONNECT" })),
            (PLATFORM.into(), NS_RECEIVER.into(), json!({ "type": "GET_STATUS", "requestId": 1 })),
            (PLATFORM.into(), NS_RECEIVER.into(), json!({ "type": "LAUNCH", "appId": "CC32E753", "requestId": 2 })),
            (PLATFORM.into(), NS_HEARTBEAT.into(), json!({ "type": "PONG" })),
            ("web-7".into(), NS_CONNECTION.into(), json!({ "type": "CONNECT" })),
        ]
    }

    fn login_msgs(token: &str) -> Vec<(String, String, Value)> {
        vec![
            ("web-7".into(), NS_SPOTIFY.into(), json!({ "type": "getInfo", "payload": {
                "remoteName": "Living Room", "deviceID": device_id("Living Room"), "deviceAPI_isGroup": false } })),
            ("web-7".into(), NS_SPOTIFY.into(), json!({ "type": "addUser", "payload": { "blob": token, "tokenType": "accesstoken" } })),
        ]
    }

    #[tokio::test]
    async fn handshake_logs_in() {
        let (result, seen, calls) = run(vec![json!({ "type": "addUserResponse", "payload": {} })]).await;
        assert_eq!(result.unwrap(), Login::LoggedIn("dev-from-receiver".into()));
        let mut expected = expected_start();
        expected.extend(login_msgs("token-1"));
        assert_eq!(seen, expected);
        assert_eq!(calls, vec![("client-1".to_owned(), "dev-from-receiver".to_owned())]);
    }

    #[tokio::test]
    async fn other_user_stops_before_add_user() {
        let ok = json!({ "type": "addUserResponse", "payload": {} });
        let (result, seen, calls) = run_as(vec![ok.clone()], "someone", false, false).await;
        assert_eq!(result.unwrap(), Login::InUse("someone".into()));
        let mut expected = expected_start();
        expected.push(login_msgs("unused").remove(0));
        assert_eq!(seen, expected);
        assert!(calls.is_empty());

        // Confirmed: logs in over them.
        let (result, seen, calls) = run_as(vec![ok.clone()], "someone", true, false).await;
        assert_eq!(result.unwrap(), Login::LoggedIn("dev-from-receiver".into()));
        assert_eq!(seen.len(), expected_start().len() + 2);
        assert_eq!(calls.len(), 1);

        // Our own account on it: no question.
        let (result, _, calls) = run_as(vec![ok], "me", false, false).await;
        assert_eq!(result.unwrap(), Login::LoggedIn("dev-from-receiver".into()));
        assert_eq!(calls.len(), 1);
    }

    #[tokio::test]
    async fn running_receiver_is_not_relaunched() {
        let ok = json!({ "type": "addUserResponse", "payload": {} });
        let (result, seen, _) = run_as(vec![ok], "someone", false, true).await;
        assert_eq!(result.unwrap(), Login::InUse("someone".into()));
        assert!(seen.iter().all(|(_, _, p)| p["type"] != "LAUNCH"), "{seen:?}");
        assert!(seen.iter().all(|(_, _, p)| p["type"] != "addUser"), "{seen:?}");
    }

    #[tokio::test]
    async fn add_user_error_fails() {
        let err = json!({ "type": "addUserError", "payload": { "status": 400, "statusString": "ERROR-INVALID", "spotifyError": 9 } });
        let (result, seen, calls) = run(vec![err]).await;
        let msg = result.unwrap_err().to_string();
        assert!(msg.contains("400") && msg.contains("ERROR-INVALID") && msg.contains("spotifyError 9"), "{msg}");
        assert_eq!(seen.len(), expected_start().len() + 2);
        assert_eq!(calls.len(), 1);
    }

    #[tokio::test]
    async fn conflict_is_retried_once() {
        let conflict = json!({ "type": "addUserError", "payload": { "status": 409, "statusString": "ERROR-CANNOT-LOAD", "spotifyError": 0 } });
        let ok = json!({ "type": "addUserResponse", "payload": {} });
        let (result, seen, calls) = run(vec![conflict.clone(), ok]).await;
        assert_eq!(result.unwrap(), Login::LoggedIn("dev-from-receiver".into()));
        let mut expected = expected_start();
        expected.extend(login_msgs("token-1"));
        expected.extend(login_msgs("token-2"));
        assert_eq!(seen, expected);
        assert_eq!(calls.len(), 2);

        // Twice refused: error, no third try.
        let (result, seen, calls) = run(vec![conflict]).await;
        assert!(result.unwrap_err().to_string().contains("409"));
        assert_eq!(seen.len(), expected_start().len() + 4);
        assert_eq!(calls.len(), 2);
    }

    #[tokio::test]
    async fn launch_error_fails() {
        let (ours, mut theirs) = tokio::io::duplex(64 * 1024);
        let receiver = tokio::spawn(async move {
            while let Some(m) = read_msg(&mut theirs).await {
                let p = m.payload.unwrap();
                if p.contains("GET_STATUS") {
                    write_msg(&mut theirs, PLATFORM, NS_RECEIVER, json!({ "type": "RECEIVER_STATUS", "status": {} })).await;
                } else if p.contains("LAUNCH") {
                    write_msg(&mut theirs, PLATFORM, NS_RECEIVER, json!({ "type": "LAUNCH_ERROR", "reason": "NOT_FOUND" })).await;
                }
            }
        });
        let r = handshake(ours, "X", false, "me", false, |_, _| async { Ok::<_, CoreError>(String::new()) }).await;
        assert!(r.unwrap_err().to_string().contains("LAUNCH_ERROR NOT_FOUND"));
        drop(receiver);
    }

    #[tokio::test]
    async fn oversized_frame_is_rejected() {
        let (ours, mut theirs) = tokio::io::duplex(1024);
        tokio::spawn(async move {
            let _ = theirs.write_all(&(MAX_FRAME as u32 + 1).to_be_bytes()).await;
            let mut sink = [0u8; 1024];
            while theirs.read(&mut sink).await.map_or(false, |n| n > 0) {}
        });
        let r = handshake(ours, "X", false, "me", false, |_, _| async { Ok::<_, CoreError>(String::new()) }).await;
        assert!(r.unwrap_err().to_string().contains("oversized"));
    }
}
