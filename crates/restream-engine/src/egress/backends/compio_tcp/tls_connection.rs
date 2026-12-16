//! Plain-or-TLS transport for fabric protocol engines.
//!
//! Compio-owned completion workers drive socket reads and writes on the egress
//! shard runtime. The synchronous protocol and rustls state machines exchange
//! bytes with those workers through bounded connection-local buffers.

use std::io::{self, Read, Write};
use std::net::Shutdown;
use std::os::unix::io::{AsRawFd, RawFd};
use std::sync::Arc;

use rustls::client::{ClientConnectionData, UnbufferedClientConnection};
use rustls::kernel::KernelConnection;
use rustls::pki_types::ServerName;
use rustls::unbuffered::{ConnectionState as TlsState, EncodeError};
use rustls::{ClientConfig, ConnectionTrafficSecrets, ProtocolVersion};

use super::{CompioTcpStream, TxPart};
use crate::egress::backend::Interest;
use crate::egress::tls::{TlsCounters, TlsEvent, ktls, supports_cipher_suite};

/// Maximum plaintext rustls decrypted before the kernel handoff and before the
/// protocol drains it (0.5-RTT server data). Above this we stop reading more
/// records until the protocol consumes what is buffered.
const MAX_EARLY_PLAINTEXT: usize = 64 * 1024;
/// Maximum bytes a handshake message may occupy (matches the post-handoff
/// parser limit).
const MAX_HANDSHAKE_MESSAGE: usize = 1 << 20;
/// Linux kTLS splits a `sendmsg` payload into records of at most this many
/// plaintext bytes when `TLS_TX_MAX_PAYLOAD_LEN` is left at its default.
const KERNEL_TLS_MAX_RECORD_PAYLOAD: u64 = 16 * 1024;
/// RFC 9846 section 5.5 allows up to 2^24.5 AES-GCM full-size records under
/// one traffic key (rustls uses 2^24). Rotate TLS 1.3 at 2^20 (a conservative
/// ~4% of that bound) so the KeyUpdate record itself and any batching
/// overshoot remain far below the negotiated AEAD limit. TLS 1.2 has no
/// KeyUpdate, so it closes when this conservative budget is reached rather
/// than letting the AEAD limit be exceeded.
const AES_GCM_TX_RECORD_LIMIT: u64 = 1 << 20;

/// Rustls `TemperCounters` equivalent: at most 32 received TLS 1.3
/// KeyUpdate messages per interval, with the interval reset by application
/// data (including `update_not_requested`, as rustls counts every KeyUpdate).
const TLS13_MAX_KEY_UPDATES_PER_INTERVAL: u8 = 32;

fn tls_tx_record_limit(version: ProtocolVersion) -> u64 {
    match version {
        ProtocolVersion::TLSv1_2 | ProtocolVersion::TLSv1_3 => AES_GCM_TX_RECORD_LIMIT,
        _ => u64::MAX,
    }
}

/// Upper bound on kernel TLS records a non-empty write of `bytes` plaintext
/// can produce. Coalescing smaller sends only reduces the true count.
fn tls_records_for_bytes(bytes: usize) -> u64 {
    if bytes == 0 {
        0
    } else {
        (bytes as u64)
            .div_ceil(KERNEL_TLS_MAX_RECORD_PAYLOAD)
            .max(1)
    }
}

enum ConnectionState {
    Plain(CompioTcpStream),
    Ktls(Box<KtlsConnection>),
    Tls(Option<Box<TlsHandshake>>),
    Failed(CompioTcpStream),
}

struct TlsHandshake {
    conn: UnbufferedClientConnection,
    sock: CompioTcpStream,
    /// Bytes handed to rustls but not yet discarded by its `BufferProgress`.
    incoming: Vec<u8>,
    /// TLS records encoded by rustls and waiting for TX buffer room.
    outgoing: Vec<u8>,
    /// Application data rustls decrypted before the handoff. It is moved to
    /// the kTLS connection and served before any kernel record.
    early_plaintext: Vec<u8>,
    /// `early_plaintext` hit its bound while rustls still had queued plaintext;
    /// the handoff must wait until the protocol drains it.
    plaintext_pending: bool,
    peer_closed: bool,
}

impl TlsHandshake {
    fn new(conn: UnbufferedClientConnection, sock: CompioTcpStream) -> Self {
        Self {
            conn,
            sock,
            incoming: Vec::new(),
            outgoing: Vec::new(),
            early_plaintext: Vec::new(),
            plaintext_pending: false,
            peer_closed: false,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum KtlsState {
    NotRequested,
    Requested,
    Enabled,
    Unsupported,
    SetupFailed,
}

/// Keys for post-handshake TLS 1.3 traffic-secret updates. Production uses
/// rustls' `KernelConnection` plus the kernel socket options; unit tests
/// substitute deterministic counters/failures so no kernel kTLS is required.
enum KtlsKeyBackend {
    Kernel {
        kernel: Box<KernelConnection<ClientConnectionData>>,
        pending_tx: Option<(u64, ConnectionTrafficSecrets)>,
    },
    #[cfg(test)]
    Test(std::rc::Rc<std::cell::RefCell<TestKeyState>>),
}

#[cfg(test)]
#[derive(Default, Debug)]
struct TestKeyState {
    rx_updates: u32,
    tx_prepared: u32,
    tx_updates: u32,
    fail_rx: bool,
    fail_tx_prepare: bool,
    fail_tx_install: bool,
    events: Vec<&'static str>,
}

impl KtlsKeyBackend {
    fn update_rx(
        &mut self,
        fd: RawFd,
        version: ProtocolVersion,
        suite: rustls::CipherSuite,
    ) -> io::Result<()> {
        match self {
            Self::Kernel { kernel, .. } => {
                let (sequence, secret) = kernel.update_rx_secret().map_err(|error| {
                    io::Error::new(
                        io::ErrorKind::InvalidData,
                        format!("rustls RX key update failed: {error}"),
                    )
                })?;
                ktls::update_rx_key(fd, version, suite, sequence, &secret)
            }
            #[cfg(test)]
            Self::Test(state) => {
                let mut state = state.borrow_mut();
                state.events.push("rx");
                if state.fail_rx {
                    return Err(io::Error::other("injected RX key install failure"));
                }
                state.rx_updates += 1;
                Ok(())
            }
        }
    }

    /// Derive the next transmit secret in rustls. The kernel key slot is not
    /// replaced until the KeyUpdate record has been transmitted under the
    /// previous key.
    fn prepare_tx(&mut self) -> io::Result<()> {
        match self {
            Self::Kernel { kernel, pending_tx } => {
                let (sequence, secret) = kernel.update_tx_secret().map_err(|error| {
                    io::Error::new(
                        io::ErrorKind::InvalidData,
                        format!("rustls TX key update failed: {error}"),
                    )
                })?;
                *pending_tx = Some((sequence, secret));
                Ok(())
            }
            #[cfg(test)]
            Self::Test(state) => {
                let mut state = state.borrow_mut();
                state.events.push("prepare_tx");
                if state.fail_tx_prepare {
                    return Err(io::Error::other("injected TX secret update failure"));
                }
                state.tx_prepared += 1;
                Ok(())
            }
        }
    }

    fn install_tx(
        &mut self,
        fd: RawFd,
        version: ProtocolVersion,
        suite: rustls::CipherSuite,
    ) -> io::Result<()> {
        match self {
            Self::Kernel { pending_tx, .. } => {
                let (sequence, secret) = pending_tx.take().ok_or_else(|| {
                    io::Error::new(
                        io::ErrorKind::InvalidData,
                        "missing pending kTLS transmit key",
                    )
                })?;
                ktls::update_tx_key(fd, version, suite, sequence, &secret)
            }
            #[cfg(test)]
            Self::Test(state) => {
                let mut state = state.borrow_mut();
                state.events.push("install_tx");
                if state.fail_tx_install {
                    return Err(io::Error::other("injected TX key install failure"));
                }
                state.tx_updates += 1;
                Ok(())
            }
        }
    }
}

#[derive(Debug, Default)]
struct TxUpdateState {
    active: bool,
    record_staged: bool,
}

struct KtlsConnection {
    stream: CompioTcpStream,
    version: ProtocolVersion,
    suite: rustls::CipherSuite,
    keys: KtlsKeyBackend,
    /// Application data rustls decrypted before the hand-off (a server that
    /// writes first, or half-RTT data): served before any kernel record.
    early_plaintext: Vec<u8>,
    handshake_buffer: Vec<u8>,
    pending_alert_level: Option<u8>,
    peer_closed: bool,
    tx_update: TxUpdateState,
    /// Upper bound on records transmitted under the current TX key (including
    /// staged bytes); reset after every successful key update install.
    tx_records: u64,
    tx_record_limit: u64,
    /// Remaining received TLS 1.3 KeyUpdates permitted in this interval.
    allowed_key_updates: u8,
    /// First fatal protocol/key error; every later read/write returns it
    /// instead of touching the socket with stale keys.
    failed: Option<(io::ErrorKind, String)>,
    #[cfg(test)]
    control_capture: Option<Vec<(Vec<u8>, u8)>>,
    #[cfg(test)]
    hold_tx_update: bool,
}

impl KtlsConnection {
    const MAX_CONTROL_RECORDS_PER_READ: usize = 8;

    #[cfg(test)]
    fn set_tx_record_limit_for_test(&mut self, limit: u64) {
        self.tx_record_limit = limit;
    }

    #[cfg(test)]
    fn tx_records_for_test(&self) -> u64 {
        self.tx_records
    }

    #[cfg(test)]
    fn for_test(stream: CompioTcpStream, keys: KtlsKeyBackend) -> Self {
        Self {
            stream,
            version: ProtocolVersion::TLSv1_3,
            suite: rustls::CipherSuite::TLS13_AES_256_GCM_SHA384,
            keys,
            early_plaintext: Vec::new(),
            handshake_buffer: Vec::new(),
            pending_alert_level: None,
            peer_closed: false,
            tx_update: TxUpdateState::default(),
            tx_records: 0,
            tx_record_limit: tls_tx_record_limit(ProtocolVersion::TLSv1_3),
            allowed_key_updates: TLS13_MAX_KEY_UPDATES_PER_INTERVAL,
            failed: None,
            control_capture: Some(Vec::new()),
            hold_tx_update: false,
        }
    }

    fn check_failed(&self) -> io::Result<()> {
        if let Some((kind, message)) = &self.failed {
            return Err(io::Error::new(*kind, message.clone()));
        }
        Ok(())
    }

    fn poison(&mut self, error: io::Error) -> io::Error {
        if self.failed.is_none() {
            self.failed = Some((error.kind(), error.to_string()));
        }
        error
    }

    fn poison_unless_would_block<T>(&mut self, result: io::Result<T>) -> io::Result<T> {
        match result {
            Err(error) if error.kind() != io::ErrorKind::WouldBlock => Err(self.poison(error)),
            other => other,
        }
    }

    fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
        self.check_failed()?;
        if let Err(error) = self.progress_tx_update() {
            return Err(self.poison_if_fatal(error));
        }
        if !self.early_plaintext.is_empty() {
            let count = buffer.len().min(self.early_plaintext.len());
            buffer[..count].copy_from_slice(&self.early_plaintext[..count]);
            self.early_plaintext.drain(..count);
            return Ok(count);
        }
        let result = self.read_records_inner(buffer, |stream, buffer| {
            stream.read_record_with_boundary(buffer)
        });
        self.poison_unless_would_block(result)
    }

    #[cfg(test)]
    fn read_with(
        &mut self,
        buffer: &mut [u8],
        mut recv_record: impl FnMut(&mut [u8]) -> io::Result<(usize, u8)>,
    ) -> io::Result<usize> {
        self.check_failed()?;
        if let Err(error) = self.progress_tx_update() {
            return Err(self.poison_if_fatal(error));
        }
        let result = self.read_records_inner(buffer, |_stream, buffer| {
            // Each closure invocation is one record in the deterministic test
            // seam, so it ends the record.
            recv_record(buffer).map(|(count, record_type)| (count, record_type, true))
        });
        self.poison_unless_would_block(result)
    }

    fn read_records_inner(
        &mut self,
        buffer: &mut [u8],
        mut recv_record: impl FnMut(&mut CompioTcpStream, &mut [u8]) -> io::Result<(usize, u8, bool)>,
    ) -> io::Result<usize> {
        if buffer.is_empty() || self.peer_closed {
            return Ok(0);
        }
        let mut control_records = 0;
        loop {
            if control_records == Self::MAX_CONTROL_RECORDS_PER_READ {
                return Err(io::Error::new(
                    io::ErrorKind::WouldBlock,
                    "kTLS control-record work budget exhausted",
                ));
            }
            let (count, record_type, record_end) = recv_record(&mut self.stream, buffer)?;
            if count == 0 {
                self.peer_closed = true;
                return Ok(0);
            }
            if record_type != ktls::RECORD_TYPE_DATA {
                control_records += 1;
            }
            match record_type {
                ktls::RECORD_TYPE_DATA => {
                    self.allowed_key_updates = TLS13_MAX_KEY_UPDATES_PER_INTERVAL;
                    return Ok(count);
                }
                ktls::RECORD_TYPE_HANDSHAKE => {
                    self.record_handshake(buffer, count, record_end)?;
                }
                ktls::RECORD_TYPE_ALERT => {
                    if Self::record_alert(
                        buffer,
                        count,
                        &mut self.pending_alert_level,
                        &mut self.peer_closed,
                    )? {
                        return Ok(0);
                    }
                }
                _ => return Err(Self::unsupported_record()),
            }
        }
    }

    /// Buffer one TLS 1.3 post-handshake message and process every complete
    /// message. Another protocol version has no post-handshake record type.
    fn record_handshake(
        &mut self,
        buffer: &[u8],
        count: usize,
        record_end: bool,
    ) -> io::Result<()> {
        if self.version != ProtocolVersion::TLSv1_3 {
            return Err(Self::unsupported_record());
        }
        if self.handshake_buffer.len().saturating_add(count)
            > MAX_HANDSHAKE_MESSAGE.saturating_add(4)
        {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "oversized TLS 1.3 post-handshake data",
            ));
        }
        self.handshake_buffer.extend_from_slice(&buffer[..count]);
        self.process_handshake_buffer(record_end)
    }

    /// Report whether an alert record closed the peer. A fatal alert fails
    /// the read; a close-notify (description 0) is a clean end of stream.
    fn record_alert(
        buffer: &[u8],
        count: usize,
        pending_alert_level: &mut Option<u8>,
        peer_closed: &mut bool,
    ) -> io::Result<bool> {
        let (level, description) = match (pending_alert_level.take(), count) {
            (None, 1) => {
                *pending_alert_level = Some(buffer[0]);
                return Ok(false);
            }
            (Some(level), 1) => (level, buffer[0]),
            (None, 2) => (buffer[0], buffer[1]),
            _ => {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "invalid TLS alert record",
                ));
            }
        };
        if description == 0 {
            *peer_closed = true;
            return Ok(true);
        }
        if level == 2 {
            return Err(io::Error::new(
                io::ErrorKind::ConnectionAborted,
                format!("peer sent TLS fatal alert {description}"),
            ));
        }
        Ok(false)
    }

    fn unsupported_record() -> io::Error {
        io::Error::new(
            io::ErrorKind::InvalidData,
            "unsupported post-handshake TLS record type",
        )
    }

    fn process_handshake_buffer(&mut self, record_end: bool) -> io::Result<()> {
        let mut key_update_requested = None;
        loop {
            if self.handshake_buffer.is_empty() {
                break;
            }
            match parse_handshake_frame(&self.handshake_buffer)? {
                None => return Ok(()),
                Some(HandshakeFrame::Ignore(frame_len)) => {
                    // Complete post-handshake messages before a KeyUpdate are
                    // legal in the same record and handled first.
                    self.handshake_buffer.drain(..frame_len);
                }
                Some(HandshakeFrame::KeyUpdate {
                    requested,
                    frame_len,
                }) => {
                    // RFC 9846 sections 5.1 and 4.7.3: a KeyUpdate must be the
                    // final handshake frame and end its TLS record. Reject
                    // both complete and partial trailing bytes before changing
                    // RX keys, and allow at most one KeyUpdate per record.
                    if self.handshake_buffer.len() != frame_len {
                        return Err(io::Error::new(
                            io::ErrorKind::InvalidData,
                            "unexpected_message: TLS 1.3 key update must be the final handshake frame in its record",
                        ));
                    }
                    if !record_end {
                        return Err(io::Error::new(
                            io::ErrorKind::InvalidData,
                            "unexpected_message: TLS 1.3 key update must end its record",
                        ));
                    }
                    if self.allowed_key_updates == 0 {
                        return Err(io::Error::new(
                            io::ErrorKind::InvalidData,
                            "too many TLS 1.3 key updates received",
                        ));
                    }
                    self.handshake_buffer.drain(..frame_len);
                    self.allowed_key_updates -= 1;
                    key_update_requested = Some(requested);
                    break;
                }
            }
        }
        let Some(requested) = key_update_requested else {
            return Ok(());
        };
        let fd = self.stream.as_raw_fd();
        self.keys.update_rx(fd, self.version, self.suite)?;
        if requested {
            self.schedule_tx_key_update()?;
        }
        Ok(())
    }

    fn schedule_tx_key_update(&mut self) -> io::Result<()> {
        if self.tx_update.active {
            return Ok(());
        }
        self.keys.prepare_tx()?;
        self.tx_update.active = true;
        self.tx_update.record_staged = false;
        self.progress_tx_update()
    }

    fn progress_tx_update(&mut self) -> io::Result<()> {
        if !self.tx_update.active {
            return Ok(());
        }
        self.stream.stored_error()?;
        if !self.tx_update.record_staged {
            // Never stage the response ahead of older application bytes, and
            // never replace the TX key before the KeyUpdate record is sent
            // under the old key.
            if self.stream.pending_write_bytes() != 0 {
                return Ok(());
            }
            self.write_control_record(
                &ktls::KEY_UPDATE_NOT_REQUESTED_MESSAGE,
                ktls::RECORD_TYPE_HANDSHAKE,
            )?;
            self.tx_update.record_staged = true;
        }
        #[cfg(test)]
        if self.hold_tx_update {
            return Ok(());
        }
        if self.stream.pending_write_bytes() != 0 {
            return Ok(());
        }
        let fd = self.stream.as_raw_fd();
        self.keys.install_tx(fd, self.version, self.suite)?;
        self.tx_update.active = false;
        self.tx_update.record_staged = false;
        self.tx_records = 0;
        Ok(())
    }

    fn write_control_record(&mut self, bytes: &[u8], record_type: u8) -> io::Result<()> {
        #[cfg(test)]
        if let Some(capture) = &mut self.control_capture {
            capture.push((bytes.to_vec(), record_type));
            return Ok(());
        }
        self.stream
            .write_control_record(bytes, record_type)
            .map(|_| ())
    }

    fn poison_if_fatal(&mut self, error: io::Error) -> io::Error {
        if error.kind() == io::ErrorKind::WouldBlock {
            error
        } else {
            self.poison(error)
        }
    }

    fn charge_tx_records(&mut self, bytes: usize) {
        self.tx_records = self.tx_records.saturating_add(tls_records_for_bytes(bytes));
    }

    fn finish_write(&mut self, result: io::Result<usize>) -> io::Result<usize> {
        let result = self.poison_unless_would_block(result)?;
        self.charge_tx_records(result);
        Ok(result)
    }

    fn prepare_write(&mut self) -> io::Result<()> {
        self.check_failed()?;
        if let Err(error) = self.progress_tx_update() {
            return Err(self.poison_if_fatal(error));
        }
        if self.tx_update.active {
            return Err(io::ErrorKind::WouldBlock.into());
        }
        // Trigger a local rotation before approaching the AEAD record limit.
        // One record is reserved for the KeyUpdate message sent under the old
        // key, so data + response stay within `tx_record_limit`.
        if self.tx_records.saturating_add(1) >= self.tx_record_limit {
            if self.version == ProtocolVersion::TLSv1_3 {
                if let Err(error) = self.schedule_tx_key_update() {
                    return Err(self.poison_if_fatal(error));
                }
            } else {
                // TLS 1.2 has no KeyUpdate/rekey handshake; close before an
                // AES-GCM confidentiality limit can be exceeded.
                let error = io::Error::new(
                    io::ErrorKind::ConnectionAborted,
                    "TLS 1.2 kTLS transmit record limit reached; closing before AEAD limit",
                );
                return Err(self.poison(error));
            }
        }
        if self.tx_update.active {
            return Err(io::ErrorKind::WouldBlock.into());
        }
        Ok(())
    }

    // `Write`-like helpers gated on any pending KeyUpdate response. They do
    // not expose a socket write while the next TX key has not been installed.
    fn write(&mut self, buffer: &[u8]) -> io::Result<usize> {
        self.prepare_write()?;
        let result = self.stream.write(buffer);
        self.finish_write(result)
    }

    fn write_vectored(&mut self, buffers: &[io::IoSlice<'_>]) -> io::Result<usize> {
        self.prepare_write()?;
        let result = self.stream.write_vectored(buffers);
        self.finish_write(result)
    }

    fn write_shared(&mut self, parts: &[TxPart<'_>]) -> io::Result<usize> {
        self.prepare_write()?;
        let result = self.stream.write_shared(parts);
        self.finish_write(result)
    }

    fn write_shared_message(&mut self, parts: &[TxPart<'_>]) -> io::Result<usize> {
        self.prepare_write()?;
        let result = self.stream.write_shared_message(parts);
        self.finish_write(result)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.check_failed()?;
        if let Err(error) = self.progress_tx_update() {
            return Err(self.poison_if_fatal(error));
        }
        let result = self.stream.flush();
        self.poison_unless_would_block(result)
    }

    fn refresh_traffic_keys(&mut self) -> io::Result<()> {
        self.check_failed()?;
        if self.version != ProtocolVersion::TLSv1_3 {
            return Err(io::Error::new(
                io::ErrorKind::Unsupported,
                "TLS key updates require TLS 1.3",
            ));
        }
        let result = self.schedule_tx_key_update();
        self.poison_unless_would_block(result)
    }
}

enum HandshakeFrame {
    Ignore(usize),
    KeyUpdate { requested: bool, frame_len: usize },
}

/// Classify one complete TLS 1.3 post-handshake message at the front of
/// `buffer`. Returns `None` when the frame is not complete yet.
fn parse_handshake_frame(buffer: &[u8]) -> io::Result<Option<HandshakeFrame>> {
    if buffer.len() < 4 {
        return Ok(None);
    }
    let message_type = buffer[0];
    let message_len =
        ((buffer[1] as usize) << 16) | ((buffer[2] as usize) << 8) | buffer[3] as usize;
    if message_len > MAX_HANDSHAKE_MESSAGE {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "oversized TLS 1.3 handshake message",
        ));
    }
    let frame_len = 4 + message_len;
    if buffer.len() < frame_len {
        return Ok(None);
    }
    match message_type {
        4 => Ok(Some(HandshakeFrame::Ignore(frame_len))),
        ktls::HANDSHAKE_TYPE_KEY_UPDATE => {
            if message_len != 1 {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "malformed TLS 1.3 key update",
                ));
            }
            let request = buffer[4];
            let requested = match request {
                ktls::KEY_UPDATE_REQUEST_NOT_REQUESTED => false,
                ktls::KEY_UPDATE_REQUEST_REQUESTED => true,
                _ => {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidData,
                        "malformed TLS 1.3 key update request",
                    ));
                }
            };
            Ok(Some(HandshakeFrame::KeyUpdate {
                requested,
                frame_len,
            }))
        }
        _ => Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("unsupported TLS 1.3 handshake message {message_type}"),
        )),
    }
}

pub(crate) struct TlsTcpConnection {
    state: ConnectionState,
    tls_version_recorded: bool,
    ktls_state: KtlsState,
    /// The owning protocol's counters; `None` for plain TCP.
    counters: Option<&'static TlsCounters>,
}

impl TlsTcpConnection {
    pub(crate) fn plain(stream: impl Into<CompioTcpStream>) -> Self {
        Self {
            state: ConnectionState::Plain(stream.into()),
            tls_version_recorded: false,
            ktls_state: KtlsState::NotRequested,
            counters: None,
        }
    }

    // Production always calls `tls_with_config` directly with an explicit
    // client config (see rtmp_shard.rs); this default-config convenience
    // wrapper is only exercised by tests.
    #[cfg(test)]
    pub(crate) fn tls(stream: impl Into<CompioTcpStream>, host: &str) -> Result<Self, String> {
        static TEST_COUNTERS: TlsCounters = TlsCounters::new();
        Self::tls_with_config(
            stream,
            host,
            crate::egress::tls::rustls_client_config(),
            &TEST_COUNTERS,
        )
    }

    /// Same as [`Self::tls`] but with an explicit `ClientConfig` and the
    /// owning protocol's counters. Production passes the destination's
    /// resolved config; tests substitute a locally generated certificate.
    pub(crate) fn tls_with_config(
        stream: impl Into<CompioTcpStream>,
        host: &str,
        config: Arc<ClientConfig>,
        counters: &'static TlsCounters,
    ) -> Result<Self, String> {
        let server_name = ServerName::try_from(host.to_string())
            .map_err(|_| format!("invalid TLS server name: {host}"))?;
        let mut config = (*config).clone();
        config.enable_secret_extraction = true;
        let connection = UnbufferedClientConnection::new(Arc::new(config), server_name)
            .map_err(|error| format!("rustls client connection init failed: {error}"))?;
        counters.record(TlsEvent::Connection);
        counters.record(TlsEvent::KtlsRequested);
        let stream: CompioTcpStream = stream.into();
        stream.start_ancillary_receive();
        Ok(Self {
            state: ConnectionState::Tls(Some(Box::new(TlsHandshake::new(connection, stream)))),
            tls_version_recorded: false,
            ktls_state: KtlsState::Requested,
            counters: Some(counters),
        })
    }

    pub(crate) fn completion_stream(&self) -> &CompioTcpStream {
        match &self.state {
            ConnectionState::Plain(stream) | ConnectionState::Failed(stream) => stream,
            ConnectionState::Ktls(connection) => &connection.stream,
            ConnectionState::Tls(Some(stream)) => &stream.sock,
            ConnectionState::Tls(None) => {
                unreachable!("TLS stream is only temporarily taken during handoff")
            }
        }
    }

    fn tcp_stream(&self) -> &CompioTcpStream {
        self.completion_stream()
    }

    /// The interest that will actually unblock a `WouldBlock`. While Rustls
    /// owns the socket (handshake, then until the kTLS handoff), the RTMP
    /// state machine's requested direction is not what gates progress: a
    /// handshake write blocks on reading the server's flight. Reporting the
    /// request there would make the completion scheduler revisit a leaf that
    /// has nothing in flight and no staged input, over and over, instead of
    /// waiting for the receive completion.
    pub(crate) fn interest_hint(&self, requested: Interest) -> Interest {
        match &self.state {
            ConnectionState::Tls(Some(stream)) => {
                let hint = Interest {
                    readable: stream.conn.wants_read()
                        || stream.sock.pending_receive_bytes() > 0
                        || !stream.incoming.is_empty(),
                    writable: stream.conn.wants_write()
                        || !stream.outgoing.is_empty()
                        || stream.sock.pending_write_bytes() > 0,
                };
                if hint.is_empty() { requested } else { hint }
            }
            ConnectionState::Ktls(connection) if connection.tx_update.active => Interest {
                readable: requested.readable,
                writable: true,
            },
            _ => requested,
        }
    }

    pub(crate) fn raw_fd(&self) -> RawFd {
        self.tcp_stream().as_raw_fd()
    }

    pub(crate) fn pending_transport_write_bytes(&self) -> usize {
        let pending = self.tcp_stream().pending_write_bytes();
        match &self.state {
            ConnectionState::Tls(Some(stream)) => pending.saturating_add(stream.outgoing.len()),
            _ => pending,
        }
    }
    pub(crate) fn resume_receive(&self) {
        self.tcp_stream().resume_receive();
    }
    pub(crate) fn has_buffered_receive(&self) -> bool {
        match &self.state {
            ConnectionState::Ktls(connection) => {
                !connection.early_plaintext.is_empty() || self.tcp_stream().has_buffered_receive()
            }
            ConnectionState::Tls(Some(stream)) => {
                !stream.early_plaintext.is_empty() || self.tcp_stream().has_buffered_receive()
            }
            _ => self.tcp_stream().has_buffered_receive(),
        }
    }

    /// Conservative estimate of rustls-internal buffered bytes not visible
    /// to `MediaPublisher::pending_bytes()`. Returns rustls' default 64KB
    /// send/receive buffer cap while the connection still has handshake or
    /// encoded data pending, `0` otherwise. This is a worst-case upper bound
    /// on the hidden buffer, not an exact occupancy count.
    pub(crate) fn rustls_pending_bytes_estimate(&self) -> usize {
        const RUSTLS_DEFAULT_BUFFER_LIMIT: usize = 64 * 1024;
        match &self.state {
            ConnectionState::Plain(_) | ConnectionState::Ktls(_) | ConnectionState::Failed(_) => 0,
            ConnectionState::Tls(Some(stream)) => {
                if stream.conn.is_handshaking()
                    || stream.conn.wants_write()
                    || !stream.outgoing.is_empty()
                {
                    RUSTLS_DEFAULT_BUFFER_LIMIT
                } else {
                    0
                }
            }
            ConnectionState::Tls(None) => 0,
        }
    }
    pub(crate) fn shutdown(&self, how: Shutdown) -> io::Result<()> {
        self.tcp_stream().shutdown(how)
    }

    fn advance_tls_handshake(&mut self) -> io::Result<()> {
        if let ConnectionState::Tls(Some(stream)) = &mut self.state {
            pump_rustls(stream)?;
            if stream.conn.is_handshaking()
                || stream.conn.wants_write()
                || !stream.outgoing.is_empty()
            {
                return Err(io::ErrorKind::WouldBlock.into());
            }
            // Handshake complete: stop the receive worker from pulling
            // post-handshake records into userspace. Bytes already staged
            // before this point are whole records the pump below consumed;
            // a partial staged record stays paused only once complete.
            if stream.incoming.is_empty() && stream.sock.pending_receive_bytes() == 0 {
                stream.sock.pause_receive();
            }
        }
        self.maybe_handoff_ktls()?;
        if matches!(self.state, ConnectionState::Tls(_)) {
            return Err(io::ErrorKind::WouldBlock.into());
        }
        Ok(())
    }

    fn maybe_handoff_ktls(&mut self) -> io::Result<()> {
        if self.ktls_state != KtlsState::Requested {
            return Ok(());
        }
        let Some(counters) = self.counters else {
            return Ok(()); // plain TCP never requests kTLS
        };
        let (version, suite, ready_to_handoff) = {
            let ConnectionState::Tls(Some(stream)) = &mut self.state else {
                return Ok(());
            };
            if stream.conn.is_handshaking() || stream.conn.wants_write() {
                return Ok(());
            }
            let Some(version) = stream.conn.protocol_version() else {
                return Ok(());
            };
            let Some(suite) = stream.conn.negotiated_cipher_suite() else {
                return Ok(());
            };
            // Every byte received so far went through rustls as whole
            // records (`pump_rustls`), so none is cut at the hand-off.
            let ready_to_handoff = !stream.plaintext_pending
                && stream.outgoing.is_empty()
                && stream.incoming.is_empty()
                && stream.sock.pending_write_bytes() == 0
                && stream.sock.pending_receive_bytes() == 0;
            (version, suite, ready_to_handoff)
        };
        if !self.tls_version_recorded {
            match version {
                ProtocolVersion::TLSv1_2 => counters.record(TlsEvent::Tls12),
                ProtocolVersion::TLSv1_3 => counters.record(TlsEvent::Tls13),
                _ => {}
            }
            self.tls_version_recorded = true;
        }
        let supported =
            supports_cipher_suite(version, suite.suite()) && ktls::supports(version, suite.suite());
        if !supported {
            counters.record(TlsEvent::KtlsAttempt);
            let ConnectionState::Tls(stream) = &mut self.state else {
                return Err(io::Error::other("TLS state changed during kTLS check"));
            };
            let tls_stream = stream.take().expect("TLS stream was checked above");
            self.state = ConnectionState::Failed(tls_stream.sock);
            self.ktls_state = KtlsState::Unsupported;
            counters.record(TlsEvent::KtlsUnsupported);
            return Err(io::Error::new(
                io::ErrorKind::Unsupported,
                format!(
                    "TLS egress requires kTLS, unsupported negotiated TLS {:?} suite {:?}",
                    version,
                    suite.suite()
                ),
            ));
        }
        if !ready_to_handoff {
            return Ok(());
        }
        counters.record(TlsEvent::KtlsAttempt);
        let stream = match &mut self.state {
            ConnectionState::Tls(stream) => stream.take().expect("TLS stream was checked above"),
            ConnectionState::Plain(_) | ConnectionState::Ktls(_) | ConnectionState::Failed(_) => {
                return Ok(());
            }
        };
        let TlsHandshake {
            conn,
            sock,
            incoming,
            outgoing,
            early_plaintext,
            plaintext_pending,
            peer_closed,
        } = *stream;
        debug_assert!(!plaintext_pending);
        debug_assert!(incoming.is_empty() && outgoing.is_empty());
        let (secrets, kernel) = match conn.dangerous_into_kernel_connection() {
            Ok(result) => result,
            Err(error) => {
                self.state = ConnectionState::Failed(sock);
                self.ktls_state = KtlsState::SetupFailed;
                counters.record(TlsEvent::KtlsError);
                return Err(io::Error::other(format!("rustls kTLS handoff: {error}")));
            }
        };
        if let Err(error) = ktls::install(sock.as_raw_fd(), version, suite.suite(), &secrets) {
            self.state = ConnectionState::Failed(sock);
            self.ktls_state = KtlsState::SetupFailed;
            counters.record(TlsEvent::KtlsError);
            return Err(error);
        }
        sock.enter_ktls();
        self.state = ConnectionState::Ktls(Box::new(KtlsConnection {
            stream: sock,
            version,
            suite: suite.suite(),
            keys: KtlsKeyBackend::Kernel {
                kernel: Box::new(kernel),
                pending_tx: None,
            },
            early_plaintext,
            handshake_buffer: Vec::new(),
            pending_alert_level: None,
            peer_closed,
            tx_update: TxUpdateState::default(),
            tx_records: 0,
            tx_record_limit: tls_tx_record_limit(version),
            allowed_key_updates: TLS13_MAX_KEY_UPDATES_PER_INTERVAL,
            failed: None,
            #[cfg(test)]
            control_capture: None,
            #[cfg(test)]
            hold_tx_update: false,
        }));
        self.ktls_state = KtlsState::Enabled;
        counters.record(TlsEvent::KtlsSuccess);
        Ok(())
    }

    #[cfg(test)]
    pub(crate) fn is_ktls(&self) -> bool {
        matches!(self.state, ConnectionState::Ktls(_))
    }

    /// Queue an unsolicited TLS 1.3 KeyUpdate on an already-handshaken kTLS
    /// connection. It is sent under the old key, then the next key is
    /// installed; application writes block until that install completes.
    /// Production also invokes this path proactively from TX record accounting.
    #[allow(dead_code)]
    pub(crate) fn refresh_traffic_keys(&mut self) -> io::Result<()> {
        match &mut self.state {
            ConnectionState::Ktls(connection) => connection.refresh_traffic_keys(),
            _ => Err(io::Error::new(
                io::ErrorKind::Unsupported,
                "TLS key updates require an established kTLS connection",
            )),
        }
    }
}

enum RustlsAction {
    Continue,
    Flush,
    Read,
    Overflow,
    Done,
}

/// Drive rustls' unbuffered state machine over the Compio stream: encode and
/// stage output, give it only whole TLS records from the receive buffer, and
/// hold plaintext read before the handoff. A partial record stays in the
/// stream buffer until its end arrives.
fn pump_rustls(handshake: &mut TlsHandshake) -> io::Result<()> {
    let TlsHandshake {
        conn,
        sock,
        incoming,
        outgoing,
        early_plaintext,
        plaintext_pending,
        peer_closed,
    } = handshake;
    loop {
        flush_outgoing(sock, outgoing)?;
        if !outgoing.is_empty() {
            return Ok(());
        }
        let action = process_rustls_records(
            conn,
            sock,
            incoming,
            outgoing,
            early_plaintext,
            plaintext_pending,
            peer_closed,
        )?;
        match action {
            RustlsAction::Continue | RustlsAction::Flush => continue,
            RustlsAction::Overflow | RustlsAction::Done => {
                return reject_records_after_close(sock, incoming, *peer_closed);
            }
            RustlsAction::Read => {
                if *peer_closed {
                    return reject_records_after_close(sock, incoming, true);
                }
                if read_whole_tls_records(sock, incoming)? {
                    continue;
                }
                if sock.receive_closed() {
                    if sock.pending_receive_bytes() > 0 || !incoming.is_empty() {
                        return Err(io::Error::new(
                            io::ErrorKind::UnexpectedEof,
                            "peer closed inside a TLS record before the kTLS hand-off",
                        ));
                    }
                    if conn.is_handshaking() {
                        return Err(io::ErrorKind::UnexpectedEof.into());
                    }
                }
                return Ok(());
            }
        }
    }
}

fn reject_records_after_close(
    sock: &CompioTcpStream,
    incoming: &[u8],
    peer_closed: bool,
) -> io::Result<()> {
    if peer_closed && (!incoming.is_empty() || sock.pending_receive_bytes() > 0) {
        return Err(io::Error::new(
            io::ErrorKind::ConnectionAborted,
            "peer sent TLS records after close_notify before the kTLS hand-off",
        ));
    }
    Ok(())
}

/// Process one unbuffered-rustls state transition and its discard amount.
/// Loops over states that make immediate progress without needing output
/// flushed or more input.
#[allow(clippy::too_many_arguments)]
fn process_rustls_records(
    conn: &mut UnbufferedClientConnection,
    sock: &mut CompioTcpStream,
    incoming: &mut Vec<u8>,
    outgoing: &mut Vec<u8>,
    early_plaintext: &mut Vec<u8>,
    plaintext_pending: &mut bool,
    peer_closed: &mut bool,
) -> io::Result<RustlsAction> {
    loop {
        if *peer_closed {
            return Ok(RustlsAction::Done);
        }
        let (discard, action) = {
            let status = conn.process_tls_records(incoming.as_mut_slice());
            let mut discard = status.discard;
            let action = match status.state {
                Ok(TlsState::ReadTraffic(traffic)) => {
                    process_read_traffic(traffic, &mut discard, early_plaintext, plaintext_pending)?
                }
                Ok(TlsState::EncodeTlsData(mut encode)) => {
                    if !outgoing.is_empty() {
                        return Err(io::Error::other(
                            "rustls encoded output while previous output was pending",
                        ));
                    }
                    encode_rustls_record(&mut encode, outgoing)?;
                    RustlsAction::Flush
                }
                Ok(TlsState::TransmitTlsData(transmit)) => {
                    transmit.done();
                    RustlsAction::Continue
                }
                Ok(TlsState::BlockedHandshake) | Ok(TlsState::WriteTraffic(_)) => {
                    RustlsAction::Read
                }
                Ok(TlsState::PeerClosed) => {
                    *peer_closed = true;
                    RustlsAction::Read
                }
                Ok(TlsState::Closed) => {
                    *peer_closed = true;
                    RustlsAction::Done
                }
                Ok(TlsState::ReadEarlyData(_)) => {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidData,
                        "unexpected early data on TLS client",
                    ));
                }
                Ok(_) => {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidData,
                        "unsupported rustls connection state",
                    ));
                }
                Err(error) => {
                    SendFatalAlert { conn, sock }.send();
                    return Err(io::Error::new(io::ErrorKind::InvalidData, error));
                }
            };
            (discard, action)
        };
        if discard > incoming.len() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "rustls discarded more input than buffered",
            ));
        }
        if discard > 0 {
            incoming.drain(..discard);
        }
        if !matches!(action, RustlsAction::Continue) {
            return Ok(action);
        }
    }
}

fn process_read_traffic(
    mut traffic: rustls::unbuffered::ReadTraffic<'_, '_, ClientConnectionData>,
    discard: &mut usize,
    early_plaintext: &mut Vec<u8>,
    plaintext_pending: &mut bool,
) -> io::Result<RustlsAction> {
    while let Some(len) = traffic.peek_len() {
        if early_plaintext.len() + len.get() > MAX_EARLY_PLAINTEXT {
            *plaintext_pending = true;
            return Ok(RustlsAction::Overflow);
        }
        match traffic.next_record() {
            Some(Ok(record)) => {
                early_plaintext.extend_from_slice(record.payload);
                // AppDataRecord::discard is added to the status discard
                // before it is applied.
                *discard = discard.saturating_add(record.discard);
            }
            Some(Err(error)) => {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    format!("rustls read failed: {error}"),
                ));
            }
            None => break,
        }
    }
    *plaintext_pending = false;
    Ok(RustlsAction::Continue)
}

/// Read every whole TLS record currently available into `incoming`.
fn read_whole_tls_records(sock: &mut CompioTcpStream, incoming: &mut Vec<u8>) -> io::Result<bool> {
    let whole = sock.complete_tls_records_len();
    if whole == 0 {
        return Ok(false);
    }
    if incoming.len().saturating_add(whole) > MAX_HANDSHAKE_MESSAGE {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "oversized TLS data before the kTLS hand-off",
        ));
    }
    let start = incoming.len();
    incoming.resize(start + whole, 0);
    let mut filled = 0;
    while filled < whole {
        match sock.read(&mut incoming[start + filled..start + whole]) {
            Ok(0) => return Err(io::ErrorKind::UnexpectedEof.into()),
            Ok(count) => filled += count,
            Err(error) if error.kind() == io::ErrorKind::WouldBlock => break,
            Err(error) => return Err(error),
        }
    }
    incoming.truncate(start + filled);
    Ok(filled > 0)
}

struct SendFatalAlert<'a> {
    conn: &'a mut UnbufferedClientConnection,
    sock: &'a mut CompioTcpStream,
}

impl SendFatalAlert<'_> {
    fn send(self) {
        let mut empty = [];
        for _ in 0..4 {
            let encoded = {
                let status = self.conn.process_tls_records(&mut empty);
                match status.state {
                    Ok(TlsState::EncodeTlsData(mut encode)) => {
                        let mut buffer = [0_u8; 512];
                        encode.encode(&mut buffer).ok().map(|n| (buffer, n))
                    }
                    Ok(TlsState::TransmitTlsData(transmit)) => {
                        transmit.done();
                        None
                    }
                    _ => break,
                }
            };
            if let Some((buffer, n)) = encoded {
                let _ = self.sock.write(&buffer[..n]);
            }
        }
    }
}

fn encode_rustls_record(
    encode: &mut rustls::unbuffered::EncodeTlsData<'_, ClientConnectionData>,
    outgoing: &mut Vec<u8>,
) -> io::Result<()> {
    let mut capacity = 16 * 1024 + 256;
    loop {
        outgoing.resize(capacity, 0);
        match encode.encode(outgoing) {
            Ok(count) => {
                outgoing.truncate(count);
                return Ok(());
            }
            Err(EncodeError::InsufficientSize(error)) => {
                if error.required_size > MAX_HANDSHAKE_MESSAGE + 512 {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidData,
                        "rustls handshake record is too large",
                    ));
                }
                capacity = error.required_size;
            }
            Err(EncodeError::AlreadyEncoded) => {
                return Err(io::Error::other(
                    "rustls handshake record was already encoded",
                ));
            }
        }
    }
}

fn flush_outgoing(sock: &mut CompioTcpStream, outgoing: &mut Vec<u8>) -> io::Result<()> {
    while !outgoing.is_empty() {
        match sock.write(outgoing) {
            Ok(0) => {
                return Err(io::Error::new(
                    io::ErrorKind::WriteZero,
                    "TLS socket write returned zero",
                ));
            }
            Ok(count) => {
                outgoing.drain(..count);
            }
            Err(error) if error.kind() == io::ErrorKind::WouldBlock => return Ok(()),
            Err(error) => return Err(error),
        }
    }
    Ok(())
}

impl Drop for TlsTcpConnection {
    fn drop(&mut self) {
        if self.tls_version_recorded
            && matches!(self.state, ConnectionState::Tls(_))
            && let Some(counters) = self.counters
        {
            counters.record(TlsEvent::UserspaceConnection);
        }
    }
}

impl Read for TlsTcpConnection {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        match self.advance_tls_handshake() {
            Ok(()) => {}
            Err(error) if error.kind() == io::ErrorKind::WouldBlock => {
                if let ConnectionState::Tls(Some(stream)) = &mut self.state
                    && !stream.early_plaintext.is_empty()
                {
                    let count = buf.len().min(stream.early_plaintext.len());
                    buf[..count].copy_from_slice(&stream.early_plaintext[..count]);
                    stream.early_plaintext.drain(..count);
                    return Ok(count);
                }
                return Err(error);
            }
            Err(error) => return Err(error),
        }
        match &mut self.state {
            ConnectionState::Plain(stream) => stream.read(buf),
            ConnectionState::Ktls(connection) => connection.read(buf),
            ConnectionState::Tls(_) => Err(io::ErrorKind::WouldBlock.into()),
            ConnectionState::Failed(_) => Err(io::Error::other("TLS handoff failed")),
        }
    }
}

impl TlsTcpConnection {
    /// Zero-copy counterpart of `write_vectored` for media: shared payload
    /// slices are queued by reference. Only plain and kTLS connections carry
    /// media; Rustls-owned sockets refuse like `write` does.
    pub(crate) fn write_shared(&mut self, parts: &[TxPart<'_>]) -> io::Result<usize> {
        self.advance_tls_handshake()?;
        match &mut self.state {
            ConnectionState::Plain(stream) => stream.write_shared(parts),
            ConnectionState::Ktls(connection) => connection.write_shared(parts),
            ConnectionState::Tls(_) => Err(io::ErrorKind::WouldBlock.into()),
            ConnectionState::Failed(_) => Err(io::Error::other("TLS handoff failed")),
        }
    }
}

impl TlsTcpConnection {
    /// See `CompioTcpStream::set_transmit_capacity`.
    pub(crate) fn set_transmit_capacity(&mut self, bytes: usize) {
        match &mut self.state {
            ConnectionState::Plain(stream) => stream.set_transmit_capacity(bytes),
            ConnectionState::Tls(Some(connection)) => connection.sock.set_transmit_capacity(bytes),
            ConnectionState::Ktls(connection) => connection.stream.set_transmit_capacity(bytes),
            ConnectionState::Tls(None) | ConnectionState::Failed(_) => {}
        }
    }

    /// `write_shared` for the rest of one message (an HTTP request): sends
    /// carry `MSG_MORE` until its last byte is staged, so kTLS records and
    /// TCP segments fill instead of each record being pushed alone.
    pub(crate) fn write_shared_message(&mut self, parts: &[TxPart<'_>]) -> io::Result<usize> {
        self.advance_tls_handshake()?;
        match &mut self.state {
            ConnectionState::Plain(stream) => stream.write_shared_message(parts),
            ConnectionState::Ktls(connection) => connection.write_shared_message(parts),
            ConnectionState::Tls(_) => Err(io::ErrorKind::WouldBlock.into()),
            ConnectionState::Failed(_) => Err(io::Error::other("TLS handoff failed")),
        }
    }
}

impl Write for TlsTcpConnection {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.advance_tls_handshake()?;
        match &mut self.state {
            ConnectionState::Plain(stream) => stream.write(buf),
            ConnectionState::Ktls(connection) => connection.write(buf),
            ConnectionState::Tls(_) => Err(io::ErrorKind::WouldBlock.into()),
            ConnectionState::Failed(_) => Err(io::Error::other("TLS handoff failed")),
        }
    }

    fn write_vectored(&mut self, bufs: &[io::IoSlice<'_>]) -> io::Result<usize> {
        self.advance_tls_handshake()?;
        match &mut self.state {
            ConnectionState::Plain(stream) => stream.write_vectored(bufs),
            ConnectionState::Ktls(connection) => connection.write_vectored(bufs),
            ConnectionState::Tls(_) => Err(io::ErrorKind::WouldBlock.into()),
            ConnectionState::Failed(_) => Err(io::Error::other("TLS handoff failed")),
        }
    }

    fn flush(&mut self) -> io::Result<()> {
        self.advance_tls_handshake()?;
        match &mut self.state {
            ConnectionState::Plain(stream) => stream.flush(),
            ConnectionState::Ktls(connection) => connection.flush(),
            ConnectionState::Tls(_) => Err(io::ErrorKind::WouldBlock.into()),
            ConnectionState::Failed(_) => Err(io::Error::other("TLS handoff failed")),
        }
    }
}

#[cfg(test)]
mod tests;
