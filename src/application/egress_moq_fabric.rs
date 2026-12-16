//! Application-side preparation of a `moqt://` output for the MoQ fabric:
//! its feed, its `OutputSpec`, and the publish-startup snapshot the shard
//! reads (tracks, decoder configurations, broadcast name, relay trust).

use std::ffi::OsString;
use std::path::{Component, Path};
use std::sync::Arc;

use crate::application::egress::PreparedOutput;
use restream_domain::models::Output;
use restream_engine::egress::backends::moq::MoqPublishStartup;
use restream_engine::egress::journal::{FeedEpoch, RingFeed};
use restream_engine::egress::policy::LeafPolicy;
use restream_engine::egress::{FeedId, OutputId, OutputSpec, ProtocolSpec};
use restream_engine::engine::MediaEngine;
use restream_engine::moq::egress::publish_startup;
use restream_moq::url::parse_moq_url;

pub(crate) struct PreparedMoqFabricFeed {
    pub(crate) feed_id: FeedId,
    pub(crate) feed: Arc<RingFeed>,
}

pub(crate) fn prepare_moq_fabric_feed(prepared: &PreparedOutput) -> PreparedMoqFabricFeed {
    PreparedMoqFabricFeed {
        feed_id: FeedId::new(format!("moq:{}", prepared.media_stage_key)),
        feed: Arc::new(RingFeed::new(
            prepared.ring.clone(),
            Arc::new(FeedEpoch::new()),
        )),
    }
}

pub(crate) fn moq_fabric_output_spec(
    output: &Output,
    generation: u64,
    feed_id: FeedId,
) -> OutputSpec {
    OutputSpec {
        id: OutputId::new(output.id.clone()),
        generation,
        feed: feed_id,
        protocol: ProtocolSpec::Moq {
            url: output.url.clone(),
        },
        policy: LeafPolicy::default(),
        progress: Default::default(),
    }
}

/// How long an output start waits for its `ca` file. A hung filesystem
/// fails this output's attempt (retried with backoff) instead of holding its
/// start task; the read itself stays on its blocking-pool thread until the
/// filesystem answers.
const MOQ_CA_READ_DEADLINE: std::time::Duration = std::time::Duration::from_secs(5);

/// All path resolution and reads stay on the blocking pool. The directory
/// and its contents must be writable only by the operator, not API users.
async fn load_moq_ca_file(
    ca_file: Option<String>,
    ca_dir: Option<OsString>,
) -> Result<Option<Vec<u8>>, String> {
    let Some(ca_file) = ca_file else {
        return Ok(None);
    };
    let read = tokio::task::spawn_blocking(move || {
        let root = ca_dir.filter(|root| !root.is_empty()).ok_or_else(|| {
            "MoQ output ca file requires operator setting RESTREAM_MOQ_CA_DIR".to_string()
        })?;
        let path = Path::new(&ca_file);
        // RootDir and Prefix are unreachable after the absolute check on
        // Unix; naming them keeps confinement independent of the platform.
        if path.is_absolute()
            || path.components().any(|part| {
                matches!(
                    part,
                    Component::ParentDir | Component::RootDir | Component::Prefix(_)
                )
            })
        {
            return Err(
                "MoQ output ca file must be relative to RESTREAM_MOQ_CA_DIR without `..`"
                    .to_string(),
            );
        }
        let root = std::fs::canonicalize(root)
            .map_err(|_| "MoQ output CA directory is unavailable".to_string())?;
        let path = std::fs::canonicalize(root.join(path)).map_err(|_| {
            "MoQ output ca file is unavailable in the configured CA directory".to_string()
        })?;
        if !path.starts_with(&root) {
            return Err(
                "MoQ output ca file resolves outside the configured CA directory".to_string(),
            );
        }
        restream_core::pem_limits::read_pem_file(&path)
            .map(Some)
            .map_err(|error| {
                if error.contains("PEM limit") {
                    format!(
                        "MoQ output ca file exceeds the {}-byte PEM limit",
                        restream_core::pem_limits::MAX_PEM_BYTES
                    )
                } else {
                    "MoQ output ca file is unreadable in the configured CA directory".to_string()
                }
            })
    });
    tokio::time::timeout(MOQ_CA_READ_DEADLINE, read)
        .await
        .map_err(|_| "MoQ output ca file read timed out".to_string())?
        .map_err(|_| "MoQ output CA loading task failed".to_string())?
}

/// The publish startup for one output: the output ring's tracks and
/// configurations, the broadcast name (`?broadcast=`, else the pipeline id)
/// and the `ca` file. Fails for a URL the leaf cannot use or an unreadable
/// `ca` file, so the attempt records the reason instead of connecting
/// without the trust the operator asked for.
pub(crate) async fn prepare_moq_fabric_startup(
    engine: &MediaEngine,
    output: &Output,
    prepared: &PreparedOutput,
) -> Result<MoqPublishStartup, String> {
    let url = parse_moq_url(&output.url).map_err(|error| error.message().to_string())?;
    let ca_dir = engine.config.moq_ca_dir.clone().map(OsString::from);
    let extra_ca_pem = load_moq_ca_file(url.ca_file, ca_dir).await?;
    let media = publish_startup(engine, &output.pipeline_id, &prepared.ring).await;
    Ok(MoqPublishStartup {
        broadcast: url.broadcast.unwrap_or_else(|| output.pipeline_id.clone()),
        extra_ca_pem,
        ..media
    })
}

#[cfg(test)]
mod tests;
