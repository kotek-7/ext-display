//! browser 向け WebRTC 配信。
//!
//! EVDI capture で得た最新 RGBA frame を background push worker が 30fps で
//! GStreamer `appsrc` へ投入し、VP8/RTP を `webrtcbin` へ渡す。
//! signaling は同一プロセス内の Axum HTTP/WebSocket server で行い、ブラウザには
//! 最小限の HTML client を返す。
//!
//! stream worker は queue を持たず、`display::VirtualDisplayTest` が公開する latest frame を
//! 毎 tick 読む。これにより browser 側が遅れても古い frame が蓄積しない。

use crate::{display::VirtualDisplayConfig, evdi::CapturedFrame, profile};
use axum::Router;
use axum::extract::{
    State,
    ws::{Message, WebSocket, WebSocketUpgrade},
};
use axum::response::{Html, IntoResponse};
use axum::routing::get;
use futures_util::{SinkExt, StreamExt};
use gst::glib;
use gst::prelude::*;
use gstreamer as gst;
use gstreamer_app as gst_app;
use gstreamer_sdp as gst_sdp;
use gstreamer_webrtc as gst_webrtc;
use serde::{Deserialize, Serialize};
use std::net::{Ipv4Addr, SocketAddr};
use std::sync::{
    Arc, Mutex,
    atomic::{AtomicBool, AtomicUsize, Ordering},
};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};
use tokio::net::TcpListener;
use tokio::sync::{mpsc, oneshot};

const DEFAULT_PORT: u16 = 8787;
const DEFAULT_BITRATE: u32 = 20_000_000;
const VIDEO_PAYLOAD_TYPE: i32 = 120;
const MAX_STREAM_FPS: u32 = 30;

/// browser 配信の状態。
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub enum StreamMode {
    #[default]
    Disabled,
    Full,
}

/// WebRTC 配信 session、push worker、signaling server をまとめて制御する。
///
/// `start` は GStreamer pipeline と HTTP/WebSocket server を起動し、`stop` は push worker、
/// server、pipeline の順に `Drop` 経路で停止する。frame source は `set_source` で外から渡す。
#[derive(Default)]
pub struct StreamController {
    mode: StreamMode,
    session: Option<Arc<Mutex<GstSession>>>,
    source_frame: Option<Arc<Mutex<Option<CapturedFrame>>>>,
    push_worker: Option<StreamPushWorker>,
    server: Option<ServerHandle>,
    last_error: Option<String>,
}

impl StreamController {
    /// WebRTC 配信を開始する。
    ///
    /// 実際の映像 push は `StreamPushWorker` が担う。ブラウザ接続時の SDP/ICE signaling は
    /// `ServerHandle` が提供する `/ws` で処理する。
    pub fn start(&mut self, config: &VirtualDisplayConfig) {
        if self.is_full_running() {
            return;
        }

        match self.try_start(config) {
            Ok((session, push_worker, server)) => {
                self.last_error = None;
                self.mode = StreamMode::Full;
                self.push_worker = Some(push_worker);
                self.session = Some(session);
                self.server = Some(server);
            }
            Err(message) => {
                log::error!("{message}");
                self.last_error = Some(message);
                self.stop();
            }
        }
    }

    /// push worker が読む latest frame source を設定する。
    ///
    /// source は毎 frame clone されるが、pixel 本体は `CapturedFrame` 内の `Arc<[u8]>` を共有する。
    pub fn set_source(&mut self, source_frame: Option<Arc<Mutex<Option<CapturedFrame>>>>) {
        self.source_frame = source_frame;
    }

    /// 配信を停止する。
    ///
    /// `push_worker` と `server` は Option を落とすことで、それぞれの `Drop` が join/shutdown を行う。
    pub fn stop(&mut self) {
        self.mode = StreamMode::Disabled;
        self.push_worker = None;
        self.server = None;
        if let Some(session) = self.session.take() {
            if let Ok(mut session) = session.lock() {
                session.stop();
            }
        }
    }

    pub fn is_active(&self) -> bool {
        !matches!(self.mode, StreamMode::Disabled)
    }

    pub fn is_running(&self) -> bool {
        self.session.is_some() && self.server.is_some()
    }

    pub fn is_full_running(&self) -> bool {
        self.is_running()
    }

    pub fn status(&self) -> String {
        match self.mode {
            StreamMode::Disabled => "未開始".to_owned(),
            StreamMode::Full => {
                let Some(server) = &self.server else {
                    return "未開始".to_owned();
                };
                let clients = server.client_count();
                if clients == 0 {
                    format!("待機中: {}", server.url())
                } else {
                    format!("配信中: {} / clients {clients}", server.url())
                }
            }
        }
    }

    pub fn url(&self) -> Option<String> {
        self.server.as_ref().map(ServerHandle::url)
    }

    pub fn last_error(&self) -> Option<&str> {
        self.last_error.as_deref()
    }

    fn try_start(
        &mut self,
        config: &VirtualDisplayConfig,
    ) -> Result<(Arc<Mutex<GstSession>>, StreamPushWorker, ServerHandle), String> {
        let (session, push_worker) = self.try_start_pipeline(config)?;
        let server = ServerHandle::start(Arc::clone(&session))?;
        Ok((session, push_worker, server))
    }

    fn try_start_pipeline(
        &mut self,
        config: &VirtualDisplayConfig,
    ) -> Result<(Arc<Mutex<GstSession>>, StreamPushWorker), String> {
        gst::init().map_err(|error| format!("GStreamer 初期化に失敗しました: {error}"))?;
        let session = Arc::new(Mutex::new(GstSession::new(config)?));
        let push_worker = StreamPushWorker::start(Arc::clone(&session), self.source_frame.clone());
        Ok((session, push_worker))
    }
}

impl Drop for StreamController {
    fn drop(&mut self) {
        self.stop();
    }
}

struct StreamPushWorker {
    stop_flag: Arc<AtomicBool>,
    join: Option<JoinHandle<()>>,
}

impl StreamPushWorker {
    fn start(
        session: Arc<Mutex<GstSession>>,
        source_frame: Option<Arc<Mutex<Option<CapturedFrame>>>>,
    ) -> Self {
        let stop_flag = Arc::new(AtomicBool::new(false));
        let worker_stop = Arc::clone(&stop_flag);
        let join = thread::spawn(move || {
            run_stream_push_worker(session, source_frame, worker_stop);
        });
        Self {
            stop_flag,
            join: Some(join),
        }
    }
}

impl Drop for StreamPushWorker {
    fn drop(&mut self) {
        self.stop_flag.store(true, Ordering::Relaxed);
        if let Some(join) = self.join.take() {
            if let Err(error) = join.join() {
                log::warn!("stream push worker join failed: {error:?}");
            }
        }
    }
}

fn run_stream_push_worker(
    session: Arc<Mutex<GstSession>>,
    source_frame: Option<Arc<Mutex<Option<CapturedFrame>>>>,
    stop_flag: Arc<AtomicBool>,
) {
    // UI repaint とは独立した固定周期で latest frame を appsrc へ送る。
    // 同じ frame を再送することは許容し、画面更新がない状態でも WebRTC の映像 clock を進める。
    let frame_interval = Duration::from_secs_f32(1.0 / MAX_STREAM_FPS as f32);
    while !stop_flag.load(Ordering::Relaxed) {
        let tick_started_at = Instant::now();
        let frame = {
            let _span = profile::span("stream.source_frame.read");
            source_frame
                .as_ref()
                .and_then(|source_frame| source_frame.lock().ok().and_then(|frame| frame.clone()))
        };
        if let Some(frame) = frame {
            let session_lock = {
                let _span = profile::span("stream.session.lock");
                session.lock()
            };
            match session_lock {
                Ok(mut session) => {
                    if let Err(message) = session.push_frame(&frame) {
                        log::warn!("{message}");
                    }
                }
                Err(_) => {
                    profile::count("stream.session.lock_failed", 1);
                }
            }
        } else {
            profile::count("stream.source_frame.empty", 1);
        }
        let elapsed = tick_started_at.elapsed();
        if elapsed < frame_interval {
            thread::sleep(frame_interval - elapsed);
        } else {
            profile::count("stream.push_loop.overrun", 1);
        }
    }
}

/// 1 browser peer に対する GStreamer/WebRTC pipeline。
///
/// pipeline は `appsrc -> videoconvert -> vp8enc -> rtpvp8pay -> webrtcbin`。
/// browser が再接続したときは `reset_peer` で `webrtcbin` を含む pipeline を作り直す。
struct GstSession {
    config: VirtualDisplayConfig,
    pipeline: gst::Pipeline,
    appsrc: gst_app::AppSrc,
    webrtc: gst::Element,
    webrtc_sink_pad: gst::Pad,
    ice_sender: Arc<Mutex<Option<mpsc::UnboundedSender<SignalMessage>>>>,
    frame_size: [usize; 2],
    frame_index: u64,
    fps: u32,
    started_at: Instant,
}

impl GstSession {
    fn new(config: &VirtualDisplayConfig) -> Result<Self, String> {
        Self::new_with_size(config, [config.width as usize, config.height as usize])
    }

    fn new_with_size(
        config: &VirtualDisplayConfig,
        frame_size: [usize; 2],
    ) -> Result<Self, String> {
        let _span = profile::span("stream.pipeline.build");
        let width = frame_size[0] as u32;
        let height = frame_size[1] as u32;
        let fps = config.refresh_rate.clamp(1, MAX_STREAM_FPS);
        let pipeline = gst::Pipeline::new();
        let branch =
            gst::parse::bin_from_description(&encoder_bin_description(width, height, fps), true)
                .map_err(|error| format!("GStreamer encoder bin を構築できません: {error}"))?;
        let appsrc = branch
            .by_name("framesrc")
            .ok_or_else(|| "GStreamer appsrc が見つかりません".to_owned())?
            .downcast::<gst_app::AppSrc>()
            .map_err(|_| "GStreamer appsrc の型が不正です".to_owned())?;
        let branch_src_pad = branch
            .static_pad("src")
            .ok_or_else(|| "GStreamer encoder bin の src pad が見つかりません".to_owned())?;
        let webrtc = gst::ElementFactory::make("webrtcbin")
            .name("webrtc")
            .property_from_str("bundle-policy", "max-bundle")
            .property("latency", 0_u32)
            .build()
            .map_err(|error| format!("GStreamer webrtcbin を作成できません: {error}"))?;
        let ice_sender = Arc::new(Mutex::new(None));
        install_ice_handler(&webrtc, Arc::clone(&ice_sender));

        pipeline.add(&branch).map_err(|error| {
            format!("GStreamer encoder bin を pipeline に追加できません: {error}")
        })?;
        pipeline.add(&webrtc).map_err(|error| {
            format!("GStreamer webrtcbin を pipeline に追加できません: {error}")
        })?;
        let template_names = webrtc
            .pad_template_list()
            .into_iter()
            .map(|template| template.name_template().to_owned())
            .collect::<Vec<_>>()
            .join(", ");
        let webrtc_sink_template = webrtc.pad_template("sink_%u").ok_or_else(|| {
            format!(
                "GStreamer webrtcbin sink pad template が見つかりません (templates: {template_names})"
            )
        })?;
        let webrtc_sink_pad = webrtc
            .request_pad(&webrtc_sink_template, Some("sink_0"), None)
            .or_else(|| webrtc.request_pad(&webrtc_sink_template, None, None))
            .ok_or_else(|| {
                format!(
                    "GStreamer webrtcbin sink pad を要求できません (templates: {template_names})"
                )
            })?;
        let transceiver =
            webrtc_sink_pad.property::<gst_webrtc::WebRTCRTPTransceiver>("transceiver");
        transceiver.set_direction(gst_webrtc::WebRTCRTPTransceiverDirection::Sendonly);
        branch_src_pad.link(&webrtc_sink_pad).map_err(|error| {
            format!("GStreamer RTP pad を webrtcbin に接続できません: {error:?}")
        })?;

        pipeline
            .set_state(gst::State::Playing)
            .map_err(|error| format!("GStreamer pipeline を開始できません: {error:?}"))?;

        Ok(Self {
            config: config.clone(),
            pipeline,
            appsrc,
            webrtc,
            webrtc_sink_pad,
            ice_sender,
            frame_size,
            frame_index: 0,
            fps,
            started_at: Instant::now(),
        })
    }

    fn reset_peer(&mut self) -> Result<(), String> {
        let config = self.config.clone();
        let replacement = Self::new_with_size(&config, self.frame_size)?;
        self.stop();
        *self = replacement;
        Ok(())
    }

    fn reset_size(&mut self, frame_size: [usize; 2]) -> Result<(), String> {
        let config = self.config.clone();
        let replacement = Self::new_with_size(&config, frame_size)?;
        self.stop();
        *self = replacement;
        Ok(())
    }

    fn set_signal_sender(&mut self, sender: Option<mpsc::UnboundedSender<SignalMessage>>) {
        if let Ok(mut ice_sender) = self.ice_sender.lock() {
            *ice_sender = sender;
        }
    }

    fn push_frame(&mut self, frame: &CapturedFrame) -> Result<(), String> {
        let _span = profile::span("stream.push_frame.total");
        // appsrc の caps は frame size 固定なので、最初の frame で実サイズが違う場合だけ
        // pipeline を作り直す。配信中の動的 resize は未対応として明示的にエラーにする。
        if frame.size != self.frame_size {
            if self.frame_index == 0 {
                log::info!(
                    "stream frame size changed before first push: {}x{} -> {}x{}",
                    self.frame_size[0],
                    self.frame_size[1],
                    frame.size[0],
                    frame.size[1]
                );
                self.reset_size(frame.size)?;
            } else {
                return Err(format!(
                    "stream frame size mismatch: expected {}x{}, got {}x{}",
                    self.frame_size[0], self.frame_size[1], frame.size[0], frame.size[1]
                ));
            }
        }

        let duration_ns = 1_000_000_000_u64 / self.fps as u64;
        let pts_ns = self.started_at.elapsed().as_nanos().min(u64::MAX as u128) as u64;
        let mut buffer = {
            let _span = profile::span("stream.buffer.alloc");
            gst::Buffer::with_size(frame.rgba.len())
                .map_err(|error| format!("GStreamer buffer 確保に失敗しました: {error}"))?
        };
        {
            let _span = profile::span("stream.buffer.copy");
            let buffer = buffer
                .get_mut()
                .ok_or_else(|| "GStreamer buffer を mutable にできません".to_owned())?;
            buffer
                .copy_from_slice(0, frame.rgba.as_ref())
                .map_err(|_| "GStreamer buffer への frame copy に失敗しました".to_owned())?;
            buffer.set_pts(gst::ClockTime::from_nseconds(pts_ns));
            buffer.set_duration(gst::ClockTime::from_nseconds(duration_ns));
        }
        {
            let _span = profile::span("stream.appsrc.push_buffer");
            self.appsrc
                .push_buffer(buffer)
                .map_err(|error| format!("GStreamer appsrc push に失敗しました: {error:?}"))?;
        }
        self.frame_index = self.frame_index.saturating_add(1);
        profile::count("stream.frame_pushed", 1);
        Ok(())
    }

    fn handle_offer(
        &mut self,
        sdp: &str,
        outgoing: mpsc::UnboundedSender<SignalMessage>,
    ) -> Result<(), String> {
        let _span = profile::span("stream.webrtc.handle_offer");
        self.set_signal_sender(Some(outgoing.clone()));
        let sdp = gst_sdp::SDPMessage::parse_buffer(sdp.as_bytes())
            .map_err(|error| format!("browser offer SDP を parse できません: {error}"))?;
        let offer =
            gst_webrtc::WebRTCSessionDescription::new(gst_webrtc::WebRTCSDPType::Offer, sdp);
        let webrtc = self.webrtc.clone();
        let answer_webrtc = webrtc.clone();
        let answer_outgoing = outgoing.clone();
        let remote_promise = gst::Promise::with_change_func(move |reply| {
            if let Err(error) = reply {
                let message = format!("remote description 設定に失敗しました: {error:?}");
                log::error!("{message}");
                let _ = answer_outgoing.send(SignalMessage::Error { message });
                return;
            }

            let webrtc = answer_webrtc.clone();
            let outgoing = answer_outgoing.clone();
            let promise = gst::Promise::with_change_func(move |reply| {
                handle_answer_promise(reply, webrtc, outgoing);
            });
            let options = gst::Structure::new_empty("options");
            answer_webrtc.emit_by_name::<()>("create-answer", &[&options, &promise]);
        });
        self.webrtc
            .emit_by_name::<()>("set-remote-description", &[&offer, &remote_promise]);
        Ok(())
    }

    fn add_ice_candidate(&self, sdp_mline_index: u32, candidate: &str) {
        self.webrtc
            .emit_by_name::<()>("add-ice-candidate", &[&sdp_mline_index, &candidate]);
    }

    fn stop(&mut self) {
        self.set_signal_sender(None);
        if let Err(error) = self.pipeline.set_state(gst::State::Null) {
            log::warn!("GStreamer pipeline stop failed: {error:?}");
        }
        self.webrtc.release_request_pad(&self.webrtc_sink_pad);
    }
}

fn handle_answer_promise(
    reply: Result<Option<&gst::StructureRef>, gst::PromiseError>,
    webrtc: gst::Element,
    outgoing: mpsc::UnboundedSender<SignalMessage>,
) {
    let result = reply
        .map_err(|error| format!("answer 作成 promise が失敗しました: {error:?}"))
        .and_then(|reply| {
            let reply = reply.ok_or_else(|| "answer 作成 reply が空です".to_owned())?;
            reply
                .get::<gst_webrtc::WebRTCSessionDescription>("answer")
                .map_err(|error| format!("answer SDP を取得できません: {error}"))
        });
    match result {
        Ok(answer) => {
            let local_promise = gst::Promise::new();
            webrtc.emit_by_name::<()>("set-local-description", &[&answer, &local_promise]);
            log::info!("webrtc answer sdp:\n{}", answer.sdp());
            let _ = outgoing.send(SignalMessage::Answer {
                sdp: answer.sdp().to_string(),
            });
        }
        Err(message) => {
            log::error!("{message}");
            let _ = outgoing.send(SignalMessage::Error { message });
        }
    }
}

fn install_ice_handler(
    webrtc: &gst::Element,
    sender: Arc<Mutex<Option<mpsc::UnboundedSender<SignalMessage>>>>,
) {
    webrtc.connect("on-ice-candidate", false, move |values| {
        let sdp_mline_index = values
            .get(1)
            .and_then(|value| value.get::<u32>().ok())
            .unwrap_or_default();
        let candidate = values
            .get(2)
            .and_then(|value| value.get::<String>().ok())
            .unwrap_or_default();
        let outgoing = sender.lock().ok().and_then(|sender| sender.clone());
        if let Some(outgoing) = outgoing {
            let _ = outgoing.send(SignalMessage::Ice {
                candidate,
                sdp_mline_index,
            });
        }
        None::<glib::Value>
    });
}

fn encoder_bin_description(source_width: u32, source_height: u32, fps: u32) -> String {
    // latency を増やさないため、appsrc/queue は downstream leaky にして古い frame を捨てる。
    // VP8 は software encoder だが、deadline/cpu-used/lag-in-frames を低遅延寄りに固定する。
    format!(
        "appsrc name=framesrc is-live=true block=false format=time do-timestamp=false \
         max-buffers=1 max-time=0 max-bytes=0 min-latency=0 max-latency=0 leaky-type=downstream \
         caps=video/x-raw,format=RGBA,width={source_width},height={source_height},framerate={fps}/1 \
         ! queue max-size-buffers=1 max-size-time=0 max-size-bytes=0 leaky=downstream \
         ! videoconvert n-threads=4 \
         ! video/x-raw,format=I420 \
         ! vp8enc deadline=1 cpu-used=8 threads=4 target-bitrate={DEFAULT_BITRATE} qos=true keyframe-max-dist={fps} lag-in-frames=0 error-resilient=default \
         ! rtpvp8pay pt={VIDEO_PAYLOAD_TYPE} \
         ! capsfilter caps=\"application/x-rtp,media=(string)video,encoding-name=(string)VP8,payload=(int){VIDEO_PAYLOAD_TYPE},clock-rate=(int)90000\""
    )
}

/// Axum HTTP/WebSocket server の lifetime 管理。
///
/// port 8787 を優先し、使用中なら OS の自動割当 port へ fallback する。
/// `Drop` で graceful shutdown を送って server thread を join する。
struct ServerHandle {
    shutdown: Option<oneshot::Sender<()>>,
    join: Option<JoinHandle<()>>,
    address: SocketAddr,
    clients: Arc<AtomicUsize>,
}

impl ServerHandle {
    fn start(session: Arc<Mutex<GstSession>>) -> Result<Self, String> {
        let (shutdown, shutdown_rx) = oneshot::channel();
        let (address_tx, address_rx) = std::sync::mpsc::channel();
        let clients = Arc::new(AtomicUsize::new(0));
        let server_clients = Arc::clone(&clients);

        let join = thread::spawn(move || {
            let runtime = match tokio::runtime::Builder::new_multi_thread()
                .enable_all()
                .build()
            {
                Ok(runtime) => runtime,
                Err(error) => {
                    let _ =
                        address_tx.send(Err(format!("Tokio runtime を作成できません: {error}")));
                    return;
                }
            };
            runtime.block_on(async move {
                let state = ServerState {
                    session,
                    clients: server_clients,
                };
                let bind = SocketAddr::from((Ipv4Addr::UNSPECIFIED, DEFAULT_PORT));
                let listener = match TcpListener::bind(bind).await {
                    Ok(listener) => listener,
                    Err(error) => {
                        log::warn!(
                            "port {DEFAULT_PORT} を使えません: {error}; 自動割当へ fallback"
                        );
                        match TcpListener::bind(SocketAddr::from((Ipv4Addr::UNSPECIFIED, 0))).await
                        {
                            Ok(listener) => listener,
                            Err(error) => {
                                let _ = address_tx.send(Err(format!(
                                    "streaming server を bind できません: {error}"
                                )));
                                return;
                            }
                        }
                    }
                };
                let address = match listener.local_addr() {
                    Ok(address) => address,
                    Err(error) => {
                        let _ = address_tx.send(Err(format!(
                            "streaming server address を取得できません: {error}"
                        )));
                        return;
                    }
                };
                let app = Router::new()
                    .route("/", get(index))
                    .route("/ws", get(websocket))
                    .with_state(state);
                let _ = address_tx.send(Ok(address));
                if let Err(error) = axum::serve(listener, app)
                    .with_graceful_shutdown(async {
                        let _ = shutdown_rx.await;
                    })
                    .await
                {
                    log::error!("streaming server failed: {error}");
                }
            });
        });

        let address = address_rx
            .recv()
            .map_err(|error| format!("streaming server 起動結果を受け取れません: {error}"))??;
        Ok(Self {
            shutdown: Some(shutdown),
            join: Some(join),
            address,
            clients,
        })
    }

    fn url(&self) -> String {
        format!("http://127.0.0.1:{}/", self.address.port())
    }

    fn client_count(&self) -> usize {
        self.clients.load(Ordering::Relaxed)
    }
}

impl Drop for ServerHandle {
    fn drop(&mut self) {
        if let Some(shutdown) = self.shutdown.take() {
            let _ = shutdown.send(());
        }
        if let Some(join) = self.join.take() {
            if let Err(error) = join.join() {
                log::warn!("streaming server join failed: {error:?}");
            }
        }
    }
}

#[derive(Clone)]
struct ServerState {
    session: Arc<Mutex<GstSession>>,
    clients: Arc<AtomicUsize>,
}

async fn index() -> Html<&'static str> {
    Html(INDEX_HTML)
}

async fn websocket(ws: WebSocketUpgrade, State(state): State<ServerState>) -> impl IntoResponse {
    ws.on_upgrade(move |socket| handle_socket(socket, state))
}

async fn handle_socket(socket: WebSocket, state: ServerState) {
    // 現状は 1 つの GstSession を共有し、browser 接続ごとに peer を作り直す。
    // 複数 browser の同時視聴は client count 表示上は可能だが、media peer は最後の接続が勝つ。
    state.clients.fetch_add(1, Ordering::Relaxed);
    profile::count("stream.websocket.client_connected", 1);
    let (mut sender, mut receiver) = socket.split();
    let (outgoing_tx, mut outgoing_rx) = mpsc::unbounded_channel::<SignalMessage>();
    if let Ok(mut session) = state.session.lock() {
        if let Err(message) = session.reset_peer() {
            let _ = outgoing_tx.send(SignalMessage::Error { message });
        }
    }

    loop {
        tokio::select! {
            maybe_message = receiver.next() => {
                let Some(Ok(message)) = maybe_message else {
                    break;
                };
                if let Message::Text(text) = message {
                    handle_signal_message(&text, &state, outgoing_tx.clone());
                }
            }
            maybe_signal = outgoing_rx.recv() => {
                let Some(signal) = maybe_signal else {
                    break;
                };
                let payload = match serde_json::to_string(&signal) {
                    Ok(payload) => payload,
                    Err(error) => {
                        log::warn!("signal JSON serialize failed: {error}");
                        continue;
                    }
                };
                if sender.send(Message::Text(payload.into())).await.is_err() {
                    break;
                }
            }
        }
    }

    if let Ok(mut session) = state.session.lock() {
        session.set_signal_sender(None);
    }
    state.clients.fetch_sub(1, Ordering::Relaxed);
}

fn handle_signal_message(
    text: &str,
    state: &ServerState,
    outgoing: mpsc::UnboundedSender<SignalMessage>,
) {
    let message = match serde_json::from_str::<SignalMessage>(text) {
        Ok(message) => message,
        Err(error) => {
            let _ = outgoing.send(SignalMessage::Error {
                message: format!("signal JSON を parse できません: {error}"),
            });
            return;
        }
    };

    match message {
        SignalMessage::Offer { sdp } => {
            let result = state
                .session
                .lock()
                .map_err(|_| "GStreamer session lock に失敗しました".to_owned())
                .and_then(|mut session| session.handle_offer(&sdp, outgoing.clone()));
            if let Err(message) = result {
                let _ = outgoing.send(SignalMessage::Error { message });
            }
        }
        SignalMessage::Ice {
            candidate,
            sdp_mline_index,
        } => {
            if let Ok(session) = state.session.lock() {
                session.add_ice_candidate(sdp_mline_index, &candidate);
            }
        }
        SignalMessage::Answer { .. } | SignalMessage::Error { .. } => {}
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "lowercase")]
enum SignalMessage {
    Offer {
        sdp: String,
    },
    Answer {
        sdp: String,
    },
    Ice {
        candidate: String,
        sdp_mline_index: u32,
    },
    Error {
        message: String,
    },
}

const INDEX_HTML: &str = r#"<!doctype html>
<html lang="ja">
<head>
  <meta charset="utf-8">
  <meta name="viewport" content="width=device-width, initial-scale=1">
  <title>Ext Display</title>
  <style>
    html, body { width: 100%; height: 100%; margin: 0; background: #111418; color: #e8edf2; font-family: system-ui, sans-serif; }
    body { display: grid; place-items: center; }
    video { width: 100vw; height: 100vh; object-fit: contain; background: #05070a; }
    #status { position: fixed; left: 12px; bottom: 10px; padding: 6px 8px; border-radius: 6px; background: rgba(0, 0, 0, 0.56); font-size: 13px; }
  </style>
</head>
<body>
  <video id="video" autoplay playsinline muted></video>
  <div id="status">connecting</div>
  <script>
    const status = document.getElementById("status");
    const video = document.getElementById("video");
    const ws = new WebSocket(`${location.protocol === "https:" ? "wss" : "ws"}://${location.host}/ws`);
    const pc = new RTCPeerConnection();

    pc.addTransceiver("video", { direction: "recvonly" });
    pc.ontrack = event => {
      if (event.streams && event.streams.length > 0) {
        video.srcObject = event.streams[0];
      } else {
        const stream = new MediaStream([event.track]);
        video.srcObject = stream;
      }
      video.play().catch(error => console.warn("video.play failed", error));
      status.textContent = "playing";
    };
    pc.oniceconnectionstatechange = () => {
      if (status.textContent !== "playing") {
        status.textContent = pc.iceConnectionState;
      }
    };
    pc.onicecandidate = event => {
      if (!event.candidate || ws.readyState !== WebSocket.OPEN) return;
      ws.send(JSON.stringify({
        type: "ice",
        candidate: event.candidate.candidate,
        sdp_mline_index: event.candidate.sdpMLineIndex ?? 0
      }));
    };

    ws.onopen = async () => {
      status.textContent = "negotiating";
      const offer = await pc.createOffer();
      await pc.setLocalDescription(offer);
      ws.send(JSON.stringify({ type: "offer", sdp: offer.sdp }));
    };
    ws.onmessage = async event => {
      const message = JSON.parse(event.data);
      if (message.type === "answer") {
        await pc.setRemoteDescription({ type: "answer", sdp: message.sdp });
      } else if (message.type === "ice") {
        await pc.addIceCandidate({ candidate: message.candidate, sdpMLineIndex: message.sdp_mline_index });
      } else if (message.type === "error") {
        status.textContent = message.message;
      }
    };
    ws.onclose = () => { status.textContent = "disconnected"; };
    ws.onerror = () => { status.textContent = "websocket error"; };
  </script>
</body>
</html>
"#;
