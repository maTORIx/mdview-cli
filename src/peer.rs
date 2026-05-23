use std::sync::Arc;

use anyhow::{anyhow, Context, Result};
use serde_json::{json, Value};
use tokio::sync::{mpsc, Mutex, Notify};
use tracing::{debug, info, warn};

use webrtc::api::APIBuilder;
use webrtc::data_channel::data_channel_message::DataChannelMessage;
use webrtc::data_channel::RTCDataChannel;
use webrtc::ice_transport::ice_candidate::{RTCIceCandidate, RTCIceCandidateInit};
use webrtc::ice_transport::ice_connection_state::RTCIceConnectionState;
use webrtc::ice_transport::ice_gatherer_state::RTCIceGathererState;
use webrtc::ice_transport::ice_server::RTCIceServer;
use webrtc::peer_connection::configuration::RTCConfiguration;
use webrtc::peer_connection::peer_connection_state::RTCPeerConnectionState;
use webrtc::peer_connection::sdp::session_description::RTCSessionDescription;
use webrtc::peer_connection::RTCPeerConnection;

use crate::signaling::SignalingClient;

pub struct HostPeer {
    pc: Arc<RTCPeerConnection>,
    local_candidates: Arc<Mutex<mpsc::UnboundedReceiver<Option<RTCIceCandidate>>>>,
}

pub struct ChannelHandle {
    dc: Arc<RTCDataChannel>,
    open_notify: Arc<Notify>,
    close_notify: Arc<Notify>,
    incoming: Arc<Mutex<mpsc::UnboundedReceiver<DataChannelMessage>>>,
}

impl Clone for ChannelHandle {
    fn clone(&self) -> Self {
        Self {
            dc: self.dc.clone(),
            open_notify: self.open_notify.clone(),
            close_notify: self.close_notify.clone(),
            incoming: self.incoming.clone(),
        }
    }
}

impl ChannelHandle {
    pub async fn wait_open(&self) -> Result<()> {
        use webrtc::data_channel::data_channel_state::RTCDataChannelState;
        // notify_one stored a permit if on_open already fired; this returns
        // immediately in that case.
        if self.dc.ready_state() == RTCDataChannelState::Open {
            return Ok(());
        }
        tokio::time::timeout(
            std::time::Duration::from_secs(20),
            self.open_notify.notified(),
        )
        .await
        .map_err(|_| anyhow!("timed out waiting for data channel open"))?;
        if self.dc.ready_state() != RTCDataChannelState::Open {
            return Err(anyhow!("data channel did not reach open state"));
        }
        Ok(())
    }
    pub async fn wait_close(&self) {
        use webrtc::data_channel::data_channel_state::RTCDataChannelState;
        if matches!(
            self.dc.ready_state(),
            RTCDataChannelState::Closed | RTCDataChannelState::Closing
        ) {
            return;
        }
        self.close_notify.notified().await;
    }
    pub async fn recv(&self) -> Option<DataChannelMessage> {
        self.incoming.lock().await.recv().await
    }
    pub async fn send_text(&self, s: String) -> Result<()> {
        self.dc
            .send_text(s)
            .await
            .map(|_| ())
            .map_err(|e| anyhow!("dc send_text: {e}"))
    }
    pub async fn send_binary(&self, b: bytes::Bytes) -> Result<()> {
        self.dc
            .send(&b)
            .await
            .map(|_| ())
            .map_err(|e| anyhow!("dc send: {e}"))
    }
}

impl HostPeer {
    pub async fn new() -> Result<Self> {
        let api = APIBuilder::new().build();
        let cfg = RTCConfiguration {
            ice_servers: vec![RTCIceServer {
                urls: vec![
                    "stun:stun.cloudflare.com:3478".to_owned(),
                    "stun:stun.l.google.com:19302".to_owned(),
                ],
                ..Default::default()
            }],
            ..Default::default()
        };
        let pc = Arc::new(
            api.new_peer_connection(cfg)
                .await
                .context("create peer connection")?,
        );

        let (cand_tx, cand_rx) = mpsc::unbounded_channel::<Option<RTCIceCandidate>>();
        pc.on_ice_candidate(Box::new(move |c| {
            let tx = cand_tx.clone();
            Box::pin(async move {
                let _ = tx.send(c);
            })
        }));

        pc.on_peer_connection_state_change(Box::new(|s: RTCPeerConnectionState| {
            Box::pin(async move {
                debug!(?s, "peer connection state");
            })
        }));
        pc.on_ice_connection_state_change(Box::new(|s: RTCIceConnectionState| {
            Box::pin(async move {
                debug!(?s, "ice connection state");
            })
        }));
        pc.on_ice_gathering_state_change(Box::new(|s: RTCIceGathererState| {
            Box::pin(async move {
                debug!(?s, "ice gathering state");
            })
        }));

        Ok(Self {
            pc,
            local_candidates: Arc::new(Mutex::new(cand_rx)),
        })
    }

    pub async fn create_data_channel(&self) -> Result<ChannelHandle> {
        let dc = self
            .pc
            .create_data_channel("mdview", None)
            .await
            .context("create data channel")?;
        let open_notify = Arc::new(Notify::new());
        let close_notify = Arc::new(Notify::new());
        let (tx, rx) = mpsc::unbounded_channel::<DataChannelMessage>();

        {
            let n = open_notify.clone();
            dc.on_open(Box::new(move || {
                let n = n.clone();
                Box::pin(async move {
                    info!("data channel opened");
                    // notify_one stores a permit so awaiters that arrive
                    // after the callback fired still see it.
                    n.notify_one();
                })
            }));
        }
        {
            let n = close_notify.clone();
            dc.on_close(Box::new(move || {
                let n = n.clone();
                Box::pin(async move {
                    info!("data channel closed");
                    n.notify_one();
                })
            }));
        }
        {
            let tx = tx.clone();
            dc.on_message(Box::new(move |msg| {
                let tx = tx.clone();
                Box::pin(async move {
                    let _ = tx.send(msg);
                })
            }));
        }
        Ok(ChannelHandle {
            dc,
            open_notify,
            close_notify,
            incoming: Arc::new(Mutex::new(rx)),
        })
    }

    pub async fn run_signaling(&self, signaling: &mut SignalingClient) -> Result<()> {
        // Create the offer.
        let offer = self.pc.create_offer(None).await.context("create_offer")?;
        self.pc
            .set_local_description(offer.clone())
            .await
            .context("set_local")?;
        signaling
            .send_json(&json!({"type": "sdp", "sdp": &offer}))
            .await?;

        let pc = self.pc.clone();
        let mut remote_answer_set = false;
        let mut pending_remote_candidates: Vec<RTCIceCandidateInit> = Vec::new();
        let mut deadline: Option<tokio::time::Instant> = None;
        loop {
            if remote_answer_set {
                match pc.connection_state() {
                    RTCPeerConnectionState::Connected => return Ok(()),
                    RTCPeerConnectionState::Failed | RTCPeerConnectionState::Closed => {
                        return Err(anyhow!("peer connection failed before data channel opened"));
                    }
                    _ => {}
                }
                if deadline.is_some_and(|d| tokio::time::Instant::now() >= d) {
                    warn!("ICE didn't complete within 15s; proceeding anyway");
                    return Ok(());
                }
            }

            tokio::select! {
                // Inbound from viewer
                m = signaling.recv() => {
                    let msg = m?.ok_or_else(|| anyhow!("signaling closed before answer"))?;
                    match msg.get("type").and_then(|v| v.as_str()) {
                        Some("sdp") => {
                            let sdp_val = msg.get("sdp").cloned()
                                .ok_or_else(|| anyhow!("sdp message missing sdp"))?;
                            let desc: RTCSessionDescription = serde_json::from_value(sdp_val)
                                .context("parse remote sdp")?;
                            pc.set_remote_description(desc.clone()).await
                                .context("set_remote_description")?;
                            remote_answer_set = true;
                            for init in pending_remote_candidates.drain(..) {
                                if let Err(e) = pc.add_ice_candidate(init).await {
                                    debug!(error = %e, "discarding stale buffered ice candidate");
                                }
                            }
                            deadline = Some(tokio::time::Instant::now() + std::time::Duration::from_secs(15));
                        }
                        Some("ice") => {
                            if let Some(cand) = msg.get("candidate").cloned() {
                                if !cand.is_null() {
                                    let init: RTCIceCandidateInit = serde_json::from_value(cand)
                                        .context("parse ice candidate")?;
                                    debug!(
                                        candidate = %candidate_summary(&init.candidate),
                                        "received remote ice candidate"
                                    );
                                    if remote_answer_set {
                                        if let Err(e) = pc.add_ice_candidate(init).await {
                                            debug!(error = %e, "discarding stale ice candidate");
                                        }
                                    } else {
                                        pending_remote_candidates.push(init);
                                    }
                                }
                            }
                        }
                        Some("peer-left") => return Err(anyhow!("viewer left before connecting")),
                        other => debug!(?other, "unhandled signaling message"),
                    }
                }
                _ = tokio::time::sleep(std::time::Duration::from_millis(150)), if remote_answer_set => {}
                // Outbound local candidate
                c = async {
                    let mut rx = self.local_candidates.lock().await;
                    rx.recv().await
                } => {
                    match c {
                        None => continue,
                        Some(opt) => {
                            let body = match opt {
                                Some(c) => match c.to_json() {
                                    Ok(init) => {
                                        debug!(
                                            candidate = %candidate_summary(&init.candidate),
                                            "sending local ice candidate"
                                        );
                                        serde_json::to_value(&init).ok().map(|v| json!({"type":"ice","candidate": v}))
                                    },
                                    Err(_) => None,
                                },
                                None => {
                                    debug!("finished local ice candidates");
                                    Some(json!({"type":"ice","candidate": Value::Null}))
                                },
                            };
                            if let Some(b) = body {
                                signaling.send_json(&b).await.ok();
                            }
                        }
                    }
                }
            }
        }
    }

    pub async fn close(&self) {
        let _ = self.pc.close().await;
    }
}

fn candidate_summary(candidate: &str) -> String {
    let parts: Vec<&str> = candidate.split_whitespace().collect();
    let typ = parts
        .windows(2)
        .find_map(|w| (w[0] == "typ").then_some(w[1]))
        .unwrap_or("unknown");
    let proto = parts.get(2).copied().unwrap_or("?");
    let addr = parts.get(4).copied().unwrap_or("?");
    let port = parts.get(5).copied().unwrap_or("?");
    format!("{typ} {proto} {addr}:{port}")
}
