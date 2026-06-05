//! localhost 限定の自動操作 API。
//!
//! `EXT_DISPLAY_CONTROL=1` のときだけ起動し、HTTP 経由で UI thread へ command を送る。
//! GUI の button 操作と同じ処理を外部コマンドから再現できるようにするための機能。

use axum::extract::State;
use axum::response::IntoResponse;
use axum::routing::{get, post};
use axum::{Json, Router};
use eframe::egui;
use serde::Serialize;
use std::env;
use std::net::{Ipv4Addr, SocketAddr};
use std::sync::{
    Arc, Mutex,
    atomic::{AtomicBool, Ordering},
    mpsc,
};
use std::thread::{self, JoinHandle};
use std::time::Duration;
use tokio::net::TcpListener;
use tokio::sync::oneshot;

const DEFAULT_PORT: u16 = 8790;

#[derive(Clone, Copy, Debug)]
pub enum ControlCommand {
    DisplayStart,
    DisplayStop,
    StreamStart,
    StreamStop,
    Shutdown,
}

pub struct ControlRequest {
    pub command: ControlCommand,
    responder: mpsc::Sender<ControlCommandResult>,
}

impl ControlRequest {
    pub fn complete(self, status: ControlStatus) {
        let _ = self.responder.send(ControlCommandResult { status });
    }
}

struct ControlCommandResult {
    status: ControlStatus,
}

#[derive(Clone, Debug, Default, Serialize)]
pub struct ControlStatus {
    pub display_state: String,
    pub display_status: String,
    pub capture_status: String,
    pub display_error: Option<String>,
    pub stream_active: bool,
    pub stream_status: String,
    pub stream_url: Option<String>,
    pub stream_error: Option<String>,
    pub frame_size: Option<[usize; 2]>,
}

pub struct ControlEndpoint {
    receiver: mpsc::Receiver<ControlRequest>,
    status: Arc<Mutex<ControlStatus>>,
    server: ControlServer,
}

impl ControlEndpoint {
    pub fn start(ctx: egui::Context) -> Option<Self> {
        let enabled = env::var("EXT_DISPLAY_CONTROL")
            .ok()
            .is_some_and(|value| matches!(value.as_str(), "1" | "true" | "yes" | "on"));
        if !enabled {
            return None;
        }

        let port = env::var("EXT_DISPLAY_CONTROL_PORT")
            .ok()
            .and_then(|value| value.parse::<u16>().ok())
            .unwrap_or(DEFAULT_PORT);
        let (sender, receiver) = mpsc::channel();
        let status = Arc::new(Mutex::new(ControlStatus::default()));
        match ControlServer::start(port, sender, Arc::clone(&status), ctx) {
            Ok(server) => Some(Self {
                receiver,
                status,
                server,
            }),
            Err(error) => {
                log::error!("control API start failed: {error}");
                None
            }
        }
    }

    pub fn try_recv(&self) -> Option<ControlRequest> {
        self.receiver.try_recv().ok()
    }

    pub fn update_status(&self, status: ControlStatus) {
        if let Ok(mut current) = self.status.lock() {
            *current = status;
        }
    }

    pub fn url(&self) -> String {
        self.server.url()
    }
}

struct ControlServer {
    shutdown: Option<oneshot::Sender<()>>,
    join: Option<JoinHandle<()>>,
    wake_stop: Arc<AtomicBool>,
    wake_join: Option<JoinHandle<()>>,
    address: SocketAddr,
}

impl ControlServer {
    fn start(
        port: u16,
        sender: mpsc::Sender<ControlRequest>,
        status: Arc<Mutex<ControlStatus>>,
        ctx: egui::Context,
    ) -> Result<Self, String> {
        let (shutdown, shutdown_rx) = oneshot::channel();
        let (address_tx, address_rx) = mpsc::channel();
        let wake_stop = Arc::new(AtomicBool::new(false));
        let wake_join = spawn_wake_thread(ctx.clone(), Arc::clone(&wake_stop));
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
                let bind = SocketAddr::from((Ipv4Addr::LOCALHOST, port));
                let listener = match TcpListener::bind(bind).await {
                    Ok(listener) => listener,
                    Err(error) => {
                        log::warn!(
                            "control API port {port} を使えません: {error}; 自動割当へ fallback"
                        );
                        match TcpListener::bind(SocketAddr::from((Ipv4Addr::LOCALHOST, 0))).await {
                            Ok(listener) => listener,
                            Err(error) => {
                                let _ = address_tx
                                    .send(Err(format!("control API を bind できません: {error}")));
                                return;
                            }
                        }
                    }
                };
                let address = match listener.local_addr() {
                    Ok(address) => address,
                    Err(error) => {
                        let _ = address_tx.send(Err(format!(
                            "control API address を取得できません: {error}"
                        )));
                        return;
                    }
                };
                let state = ControlState {
                    sender,
                    status,
                    ctx,
                };
                let app = Router::new()
                    .route("/status", get(status_handler))
                    .route("/display/start", post(display_start))
                    .route("/display/stop", post(display_stop))
                    .route("/stream/start", post(stream_start))
                    .route("/stream/stop", post(stream_stop))
                    .route("/shutdown", post(shutdown_handler))
                    .with_state(state);
                let _ = address_tx.send(Ok(address));
                if let Err(error) = axum::serve(listener, app)
                    .with_graceful_shutdown(async {
                        let _ = shutdown_rx.await;
                    })
                    .await
                {
                    log::error!("control API failed: {error}");
                }
            });
        });

        let address = address_rx
            .recv()
            .map_err(|error| format!("control API 起動結果を受け取れません: {error}"))??;
        log::info!("control API enabled: http://{address}");
        Ok(Self {
            shutdown: Some(shutdown),
            join: Some(join),
            wake_stop,
            wake_join: Some(wake_join),
            address,
        })
    }

    fn url(&self) -> String {
        format!("http://{}", self.address)
    }
}

impl Drop for ControlServer {
    fn drop(&mut self) {
        if let Some(shutdown) = self.shutdown.take() {
            let _ = shutdown.send(());
        }
        self.wake_stop.store(true, Ordering::Relaxed);
        if let Some(join) = self.wake_join.take() {
            if let Err(error) = join.join() {
                log::warn!("control wake thread join failed: {error:?}");
            }
        }
        if let Some(join) = self.join.take() {
            if let Err(error) = join.join() {
                log::warn!("control API join failed: {error:?}");
            }
        }
    }
}

fn spawn_wake_thread(ctx: egui::Context, stop_flag: Arc<AtomicBool>) -> JoinHandle<()> {
    thread::spawn(move || {
        while !stop_flag.load(Ordering::Relaxed) {
            ctx.request_repaint_of(egui::ViewportId::ROOT);
            thread::sleep(Duration::from_millis(50));
        }
    })
}

#[derive(Clone)]
struct ControlState {
    sender: mpsc::Sender<ControlRequest>,
    status: Arc<Mutex<ControlStatus>>,
    ctx: egui::Context,
}

#[derive(Serialize)]
struct CommandResponse {
    accepted: bool,
    completed: bool,
    command: &'static str,
    status: Option<ControlStatus>,
    error: Option<String>,
}

async fn status_handler(State(state): State<ControlState>) -> impl IntoResponse {
    let status = state.status.lock().ok().map(|status| status.clone());
    Json(status.unwrap_or_default())
}

async fn display_start(State(state): State<ControlState>) -> impl IntoResponse {
    send_command(&state, ControlCommand::DisplayStart, "display_start")
}

async fn display_stop(State(state): State<ControlState>) -> impl IntoResponse {
    send_command(&state, ControlCommand::DisplayStop, "display_stop")
}

async fn stream_start(State(state): State<ControlState>) -> impl IntoResponse {
    send_command(&state, ControlCommand::StreamStart, "stream_start")
}

async fn stream_stop(State(state): State<ControlState>) -> impl IntoResponse {
    send_command(&state, ControlCommand::StreamStop, "stream_stop")
}

async fn shutdown_handler(State(state): State<ControlState>) -> impl IntoResponse {
    send_command(&state, ControlCommand::Shutdown, "shutdown")
}

fn send_command(
    state: &ControlState,
    command: ControlCommand,
    name: &'static str,
) -> Json<CommandResponse> {
    let (response_tx, response_rx) = mpsc::channel();
    let request = ControlRequest {
        command,
        responder: response_tx,
    };
    let accepted = state.sender.send(request).is_ok();
    state.ctx.request_repaint_of(egui::ViewportId::ROOT);
    if !accepted {
        return Json(CommandResponse {
            accepted: false,
            completed: false,
            command: name,
            status: None,
            error: Some("control command を送信できません".to_owned()),
        });
    }

    match response_rx.recv_timeout(Duration::from_secs(5)) {
        Ok(result) => Json(CommandResponse {
            accepted: true,
            completed: true,
            command: name,
            status: Some(result.status),
            error: None,
        }),
        Err(error) => Json(CommandResponse {
            accepted: true,
            completed: false,
            command: name,
            status: state.status.lock().ok().map(|status| status.clone()),
            error: Some(format!(
                "control command の処理完了を待てませんでした: {error}"
            )),
        }),
    }
}
