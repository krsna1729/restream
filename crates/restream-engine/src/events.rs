//! Bounded in-memory lifecycle event log.
//!
//! Captures stage/ingest/egress transitions so operators and agents can
//! answer "what changed recently?" without running full diagnostics.
//! Events are derived from engine state changes, not from polling.
//!
//! The log is bounded at `MAX_EVENTS` entries (FIFO eviction). All access
//! is through a `std::sync::Mutex` so the log can be written from tokio
//! tasks and blocking OS threads alike without async overhead. Each event
//! is also offered to the application's bounded sink: emitting never waits
//! for queue space. Drops are counted and signal one coalescing wake so
//! the application can reread current state without the missing event.

use std::collections::VecDeque;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::SystemTime;

use serde::Serialize;
use tokio::sync::{Notify, mpsc};

/// Maximum number of events retained. Oldest are evicted when exceeded.
pub const MAX_EVENTS: usize = 1000;

/// Events the sink holds for its consumer: it may fall as far behind as the
/// log retains.
pub const EVENT_SINK_CAPACITY: usize = MAX_EVENTS;

// ─── Event kinds ─────────────────────────────────────────────────────────────

// Serde note: `rename_all` on an enum only renames VARIANT names. To get camelCase
// field names inside each variant we use `#[serde(rename)]` per field.
#[derive(Debug, Clone, Serialize)]
#[serde(tag = "kind", rename_all = "camelCase")]
pub enum EventKind {
    IngestConnected {
        #[serde(rename = "pipelineId")]
        pipeline_id: String,
        protocol: String,
        #[serde(rename = "streamKey")]
        #[serde(skip_serializing)]
        stream_key: String,
    },
    IngestDisconnected {
        #[serde(rename = "pipelineId")]
        pipeline_id: String,
        protocol: String,
    },
    /// The ingest recorded the stream probe an output plans its tracks from.
    /// No other event reports it — it is media-plane state, not a topology
    /// change — so the reconciler wakes on this one to start an output whose
    /// start was waiting for it.
    IngestProbed {
        #[serde(rename = "pipelineId")]
        pipeline_id: String,
        protocol: String,
    },
    StageRegistered {
        #[serde(rename = "pipelineId")]
        pipeline_id: String,
        encoding: String,
    },
    StageWaitingForCapacity {
        #[serde(rename = "pipelineId")]
        pipeline_id: String,
        encoding: String,
        backend: String,
    },
    StageBackendSpawned {
        #[serde(rename = "pipelineId")]
        pipeline_id: String,
        encoding: String,
        backend: String,
        #[serde(skip_serializing)]
        pid: Option<u32>,
    },
    StageFirstInput {
        #[serde(rename = "pipelineId")]
        pipeline_id: String,
        encoding: String,
    },
    StageFirstOutput {
        #[serde(rename = "pipelineId")]
        pipeline_id: String,
        encoding: String,
    },
    StageFailed {
        #[serde(rename = "pipelineId")]
        pipeline_id: String,
        encoding: String,
        error: String,
    },
    StageStopped {
        #[serde(rename = "pipelineId")]
        pipeline_id: String,
        encoding: String,
    },
    EgressStarted {
        #[serde(rename = "pipelineId")]
        pipeline_id: String,
        #[serde(rename = "outputId")]
        output_id: String,
    },
    EgressStopped {
        #[serde(rename = "pipelineId")]
        pipeline_id: String,
        #[serde(rename = "outputId")]
        output_id: String,
    },
    EgressFailed {
        #[serde(rename = "pipelineId")]
        pipeline_id: String,
        #[serde(rename = "outputId")]
        output_id: String,
        phase: String,
        error: String,
    },
}

impl EventKind {
    pub fn event_type(&self) -> &'static str {
        match self {
            Self::IngestConnected { .. } => "ingest.connected",
            Self::IngestDisconnected { .. } => "ingest.disconnected",
            Self::IngestProbed { .. } => "ingest.probed",
            Self::StageRegistered { .. } => "stage.registered",
            Self::StageWaitingForCapacity { .. } => "stage.waitingForCapacity",
            Self::StageBackendSpawned { .. } => "stage.backendSpawned",
            Self::StageFirstInput { .. } => "stage.firstInput",
            Self::StageFirstOutput { .. } => "stage.firstOutput",
            Self::StageFailed { .. } => "stage.failed",
            Self::StageStopped { .. } => "stage.stopped",
            Self::EgressStarted { .. } => "egress.started",
            Self::EgressStopped { .. } => "egress.stopped",
            Self::EgressFailed { .. } => "egress.failed",
        }
    }

    pub fn pipeline_id(&self) -> &str {
        match self {
            Self::IngestConnected { pipeline_id, .. }
            | Self::IngestDisconnected { pipeline_id, .. }
            | Self::IngestProbed { pipeline_id, .. }
            | Self::StageRegistered { pipeline_id, .. }
            | Self::StageWaitingForCapacity { pipeline_id, .. }
            | Self::StageBackendSpawned { pipeline_id, .. }
            | Self::StageFirstInput { pipeline_id, .. }
            | Self::StageFirstOutput { pipeline_id, .. }
            | Self::StageFailed { pipeline_id, .. }
            | Self::StageStopped { pipeline_id, .. }
            | Self::EgressStarted { pipeline_id, .. }
            | Self::EgressStopped { pipeline_id, .. }
            | Self::EgressFailed { pipeline_id, .. } => pipeline_id,
        }
    }

    pub fn output_id(&self) -> Option<&str> {
        match self {
            Self::EgressStarted { output_id, .. }
            | Self::EgressStopped { output_id, .. }
            | Self::EgressFailed { output_id, .. } => Some(output_id),
            _ => None,
        }
    }

    pub fn message(&self) -> String {
        match self {
            Self::IngestConnected { protocol, .. } => {
                format!("{} publisher connected", protocol.to_uppercase())
            }
            Self::IngestDisconnected { protocol, .. } => {
                format!("{} publisher disconnected", protocol.to_uppercase())
            }
            Self::IngestProbed { protocol, .. } => {
                format!("{} publisher probed", protocol.to_uppercase())
            }
            Self::StageRegistered { encoding, .. } => format!("Stage registered: {}", encoding),
            Self::StageWaitingForCapacity {
                encoding, backend, ..
            } => {
                format!("Stage waiting for capacity: {} ({})", encoding, backend)
            }
            Self::StageBackendSpawned {
                encoding, backend, ..
            } => {
                format!("Stage backend spawned: {} ({})", encoding, backend)
            }
            Self::StageFirstInput { encoding, .. } => {
                format!("Stage first input: {}", encoding)
            }
            Self::StageFirstOutput { encoding, .. } => {
                format!("Stage first output: {}", encoding)
            }
            Self::StageFailed {
                encoding, error, ..
            } => {
                format!("Stage failed: {} ({})", encoding, error)
            }
            Self::StageStopped { encoding, .. } => format!("Stage stopped: {}", encoding),
            Self::EgressStarted { output_id, .. } => format!("Output started: {}", output_id),
            Self::EgressStopped { output_id, .. } => format!("Output stopped: {}", output_id),
            Self::EgressFailed {
                output_id,
                phase,
                error,
                ..
            } => format!("Output failed: {} during {} ({})", output_id, phase, error),
        }
    }
}

// ─── Event ───────────────────────────────────────────────────────────────────

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Event {
    /// Monotonically increasing sequence number within this process lifetime.
    pub seq: u64,
    #[serde(serialize_with = "restream_domain::timestamp::serialize")]
    pub timestamp: SystemTime,
    #[serde(flatten)]
    pub kind: EventKind,
}

// ─── EventLog ────────────────────────────────────────────────────────────────

pub struct EventLog {
    inner: Mutex<EventLogInner>,
    /// Events the sink did not take since start: its channel was full, or
    /// its consumer gone.
    sink_dropped: AtomicU64,
}

struct EventSink {
    tx: mpsc::Sender<Event>,
    missed: Arc<Notify>,
}

struct EventLogInner {
    events: VecDeque<Event>,
    next_seq: u64,
    sink: Option<EventSink>,
}

impl Default for EventLog {
    fn default() -> Self {
        Self::new()
    }
}

impl EventLog {
    pub fn new() -> Self {
        Self {
            inner: Mutex::new(EventLogInner {
                events: VecDeque::with_capacity(MAX_EVENTS),
                next_seq: 1,
                sink: None,
            }),
            sink_dropped: AtomicU64::new(0),
        }
    }

    /// Offer every event emitted from now on to `tx`, created with
    /// [`EVENT_SINK_CAPACITY`]. The sink's single consumer awaits the returned
    /// notifier for a coalesced wake whenever an event could not be sent.
    pub fn set_sink(&self, tx: mpsc::Sender<Event>) -> Arc<Notify> {
        let missed = Arc::new(Notify::new());
        restream_sync::lock::lock(&self.inner).sink = Some(EventSink {
            tx,
            missed: missed.clone(),
        });
        missed
    }

    /// Events the sink did not take since start.
    pub fn sink_dropped(&self) -> u64 {
        self.sink_dropped.load(Ordering::Relaxed)
    }

    /// Emit an event. The oldest event is evicted when the log is full; the
    /// sink gets the new event as long as its channel is open and has room.
    pub fn emit(&self, kind: EventKind) {
        let mut inner = restream_sync::lock::lock(&self.inner);
        let event = Event {
            seq: inner.next_seq,
            timestamp: SystemTime::now(),
            kind,
        };
        inner.next_seq += 1;
        if inner.events.len() == MAX_EVENTS {
            inner.events.pop_front();
        }
        if let Some(sink) = &inner.sink {
            match sink.tx.try_reserve() {
                Ok(permit) => permit.send(event.clone()),
                Err(_) => {
                    self.sink_dropped.fetch_add(1, Ordering::Relaxed);
                    sink.missed.notify_one();
                }
            }
        }
        inner.events.push_back(event);
    }

    /// Return up to `limit` most-recent events, optionally filtered by pipeline.
    pub fn recent(&self, limit: usize, pipeline_id: Option<&str>) -> Vec<Event> {
        let inner = restream_sync::lock::lock(&self.inner);
        inner
            .events
            .iter()
            .rev()
            .filter(|e| {
                pipeline_id
                    .map(|pid| e.kind.pipeline_id() == pid)
                    .unwrap_or(true)
            })
            .take(limit)
            .cloned()
            .collect::<Vec<_>>()
            .into_iter()
            .rev()
            .collect()
    }
}

// ─── Tests ───────────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;

    fn connected(pid: &str) -> EventKind {
        EventKind::IngestConnected {
            pipeline_id: pid.to_string(),
            protocol: "rtmp".to_string(),
            stream_key: "key".to_string(),
        }
    }

    #[test]
    fn recent_returns_events_in_chronological_order() {
        let log = EventLog::new();
        log.emit(connected("p1"));
        log.emit(connected("p2"));
        log.emit(connected("p3"));
        let events = log.recent(100, None);
        assert_eq!(events.len(), 3);
        assert!(events[0].seq < events[1].seq);
        assert!(events[1].seq < events[2].seq);
    }

    /// An event's JSON `timestamp` is RFC 3339 in `Z` with 0, 3, 6 or 9
    /// fractional digits (`recentEvents`, `/api/v1/events`).
    #[test]
    fn event_json_timestamp_is_rfc3339_in_z_with_whole_digit_groups() {
        let log = EventLog::new();
        log.emit(connected("p1"));
        let json = serde_json::to_value(&log.recent(1, None)[0]).unwrap();
        let ts = json["timestamp"].as_str().unwrap();
        let shape: String = ts
            .chars()
            .map(|c| if c.is_ascii_digit() { 'd' } else { c })
            .collect();
        assert!(
            [
                "dddd-dd-ddTdd:dd:ddZ",
                "dddd-dd-ddTdd:dd:dd.dddZ",
                "dddd-dd-ddTdd:dd:dd.ddddddZ",
                "dddd-dd-ddTdd:dd:dd.dddddddddZ",
            ]
            .contains(&shape.as_str()),
            "{ts}"
        );
    }

    #[test]
    fn recent_filters_by_pipeline_id() {
        let log = EventLog::new();
        log.emit(connected("p1"));
        log.emit(connected("p2"));
        log.emit(connected("p1"));
        let p1 = log.recent(100, Some("p1"));
        assert_eq!(p1.len(), 2);
        assert!(p1.iter().all(|e| e.kind.pipeline_id() == "p1"));
    }

    #[test]
    fn recent_respects_limit() {
        let log = EventLog::new();
        for _ in 0..10 {
            log.emit(connected("p1"));
        }
        assert_eq!(log.recent(3, None).len(), 3);
    }

    #[test]
    fn bounded_evicts_oldest() {
        let log = EventLog::new();
        // Emit MAX_EVENTS + 1 events
        for i in 0..=(MAX_EVENTS as u64) {
            let _ = i; // suppress unused warning
            log.emit(connected("p1"));
        }
        let events = log.recent(MAX_EVENTS + 1, None);
        assert_eq!(events.len(), MAX_EVENTS);
        // The first seq in the log should be > 1 (oldest evicted)
        assert!(events[0].seq > 1);
    }

    #[test]
    fn event_type_returns_correct_string_for_all_variants() {
        assert_eq!(
            EventKind::IngestConnected {
                pipeline_id: "p".into(),
                protocol: "rtmp".into(),
                stream_key: "k".into()
            }
            .event_type(),
            "ingest.connected"
        );
        assert_eq!(
            EventKind::IngestDisconnected {
                pipeline_id: "p".into(),
                protocol: "srt".into()
            }
            .event_type(),
            "ingest.disconnected"
        );
        assert_eq!(
            EventKind::IngestProbed {
                pipeline_id: "p".into(),
                protocol: "hls".into()
            }
            .event_type(),
            "ingest.probed"
        );
        assert_eq!(
            EventKind::StageRegistered {
                pipeline_id: "p".into(),
                encoding: "720p".into()
            }
            .event_type(),
            "stage.registered"
        );
        assert_eq!(
            EventKind::StageStopped {
                pipeline_id: "p".into(),
                encoding: "720p".into()
            }
            .event_type(),
            "stage.stopped"
        );
        assert_eq!(
            EventKind::EgressStarted {
                pipeline_id: "p".into(),
                output_id: "o1".into()
            }
            .event_type(),
            "egress.started"
        );
        assert_eq!(
            EventKind::EgressStopped {
                pipeline_id: "p".into(),
                output_id: "o1".into()
            }
            .event_type(),
            "egress.stopped"
        );
        assert_eq!(
            EventKind::EgressFailed {
                pipeline_id: "p".into(),
                output_id: "o1".into(),
                phase: "sending".into(),
                error: "timeout".into()
            }
            .event_type(),
            "egress.failed"
        );
    }

    #[test]
    fn output_id_is_some_for_egress_variants_and_none_for_ingest() {
        let egress_started = EventKind::EgressStarted {
            pipeline_id: "p".into(),
            output_id: "out-1".into(),
        };
        assert_eq!(egress_started.output_id(), Some("out-1"));

        let egress_stopped = EventKind::EgressStopped {
            pipeline_id: "p".into(),
            output_id: "out-2".into(),
        };
        assert_eq!(egress_stopped.output_id(), Some("out-2"));

        let egress_failed = EventKind::EgressFailed {
            pipeline_id: "p".into(),
            output_id: "out-3".into(),
            phase: "connecting".into(),
            error: "refused".into(),
        };
        assert_eq!(egress_failed.output_id(), Some("out-3"));

        let ingest = EventKind::IngestConnected {
            pipeline_id: "p".into(),
            protocol: "rtmp".into(),
            stream_key: "k".into(),
        };
        assert!(ingest.output_id().is_none());

        let stage = EventKind::StageRegistered {
            pipeline_id: "p".into(),
            encoding: "source".into(),
        };
        assert!(stage.output_id().is_none());
    }

    #[test]
    fn message_contains_identifying_info_for_all_variants() {
        assert!(
            EventKind::IngestConnected {
                pipeline_id: "p".into(),
                protocol: "rtmp".into(),
                stream_key: "k".into()
            }
            .message()
            .contains("RTMP")
        );

        assert!(
            EventKind::IngestDisconnected {
                pipeline_id: "p".into(),
                protocol: "srt".into()
            }
            .message()
            .contains("SRT")
        );

        assert!(
            EventKind::StageRegistered {
                pipeline_id: "p".into(),
                encoding: "720p".into()
            }
            .message()
            .contains("720p")
        );

        assert!(
            EventKind::StageWaitingForCapacity {
                pipeline_id: "p".into(),
                encoding: "720p".into(),
                backend: "externalFfmpeg".into()
            }
            .message()
            .contains("waiting for capacity")
        );

        assert!(
            EventKind::StageFirstOutput {
                pipeline_id: "p".into(),
                encoding: "720p".into()
            }
            .message()
            .contains("first output")
        );

        assert!(
            EventKind::StageStopped {
                pipeline_id: "p".into(),
                encoding: "source".into()
            }
            .message()
            .contains("source")
        );

        assert!(
            EventKind::EgressStarted {
                pipeline_id: "p".into(),
                output_id: "out-abc".into()
            }
            .message()
            .contains("out-abc")
        );

        assert!(
            EventKind::EgressStopped {
                pipeline_id: "p".into(),
                output_id: "out-abc".into()
            }
            .message()
            .contains("out-abc")
        );

        let failed_msg = EventKind::EgressFailed {
            pipeline_id: "p".into(),
            output_id: "out-abc".into(),
            phase: "sending".into(),
            error: "connection reset".into(),
        }
        .message();
        assert!(failed_msg.contains("out-abc"));
        assert!(failed_msg.contains("sending"));
        assert!(failed_msg.contains("connection reset"));
    }

    #[test]
    fn set_sink_receives_emitted_events() {
        let log = EventLog::new();
        let (tx, mut rx) = tokio::sync::mpsc::channel(EVENT_SINK_CAPACITY);
        log.set_sink(tx);
        log.emit(connected("p1"));

        let event = rx.try_recv().expect("event in channel");
        assert_eq!(event.kind.pipeline_id(), "p1");
        assert_eq!(log.sink_dropped(), 0);
    }

    /// A consumer that stops reading never stalls the engine thread that
    /// emits: once its channel is full, each further event is dropped from
    /// the sink and counted, while the log still records it. Room the
    /// consumer frees is used again.
    #[test]
    fn a_full_sink_drops_and_counts_events_without_blocking() {
        let log = EventLog::new();
        let (tx, mut rx) = tokio::sync::mpsc::channel(2);
        log.set_sink(tx);

        for pipeline in ["p1", "p2", "p3", "p4"] {
            log.emit(connected(pipeline));
        }

        assert_eq!(log.sink_dropped(), 2);
        assert_eq!(log.recent(10, Some("p4"))[0].kind.pipeline_id(), "p4");
        let delivered: Vec<String> = std::iter::from_fn(|| rx.try_recv().ok())
            .map(|event| event.kind.pipeline_id().to_string())
            .collect();
        assert_eq!(delivered, ["p1", "p2"]);
        log.emit(connected("p5"));
        assert_eq!(log.sink_dropped(), 2);
        assert_eq!(
            rx.try_recv()
                .map(|event| event.kind.pipeline_id().to_string()),
            Ok("p5".to_string())
        );

        drop(rx);
        log.emit(connected("p6"));
        assert_eq!(log.sink_dropped(), 3, "a closed sink also counts");
        assert_eq!(log.recent(1, None)[0].kind.pipeline_id(), "p6");
    }
}
