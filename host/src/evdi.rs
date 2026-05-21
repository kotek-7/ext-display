use crate::display::VirtualDisplayConfig;
use std::ffi::{c_int, c_uint, c_void};
use std::fmt;
use std::fs;
use std::path::Path;
use std::process::Command;
use std::sync::{
    Arc,
    atomic::{AtomicBool, Ordering},
    mpsc::{self, Receiver, Sender},
};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

type EvdiHandle = *mut c_void;

const EVDI_AVAILABLE: i32 = 0;
const BUFFER_ID: i32 = 1;
const BYTES_PER_PIXEL: usize = 4;
const MAX_DIRTY_RECTS: usize = 16;
const DRM_FORMAT_XRGB8888: u32 = fourcc(b'X', b'R', b'2', b'4');
const DRM_FORMAT_XBGR8888: u32 = fourcc(b'X', b'B', b'2', b'4');
const DRM_FORMAT_ARGB8888: u32 = fourcc(b'A', b'R', b'2', b'4');
const DRM_FORMAT_ABGR8888: u32 = fourcc(b'A', b'B', b'2', b'4');

const fn fourcc(a: u8, b: u8, c: u8, d: u8) -> u32 {
    a as u32 | ((b as u32) << 8) | ((c as u32) << 16) | ((d as u32) << 24)
}

#[repr(C)]
#[derive(Clone, Copy, Debug, Default)]
struct EvdiRect {
    x1: c_int,
    y1: c_int,
    x2: c_int,
    y2: c_int,
}

#[repr(C)]
#[derive(Clone, Copy, Debug, Default)]
struct EvdiMode {
    width: c_int,
    height: c_int,
    refresh_rate: c_int,
    bits_per_pixel: c_int,
    pixel_format: c_uint,
}

#[repr(C)]
struct EvdiBuffer {
    id: c_int,
    buffer: *mut c_void,
    width: c_int,
    height: c_int,
    stride: c_int,
    rects: *mut EvdiRect,
    rect_count: c_int,
}

#[repr(C)]
#[derive(Clone, Copy)]
struct EvdiCursorSet {
    hot_x: i32,
    hot_y: i32,
    width: u32,
    height: u32,
    enabled: u8,
    buffer_length: u32,
    buffer: *mut u32,
    pixel_format: u32,
    stride: u32,
}

#[repr(C)]
#[derive(Clone, Copy)]
struct EvdiCursorMove {
    x: i32,
    y: i32,
}

#[repr(C)]
#[derive(Clone, Copy)]
struct EvdiDdcciData {
    address: u16,
    flags: u16,
    buffer_length: u32,
    buffer: *mut u8,
}

#[repr(C)]
struct EvdiEventContext {
    dpms_handler: Option<extern "C" fn(c_int, *mut c_void)>,
    mode_changed_handler: Option<extern "C" fn(EvdiMode, *mut c_void)>,
    update_ready_handler: Option<extern "C" fn(c_int, *mut c_void)>,
    crtc_state_handler: Option<extern "C" fn(c_int, *mut c_void)>,
    cursor_set_handler: Option<extern "C" fn(EvdiCursorSet, *mut c_void)>,
    cursor_move_handler: Option<extern "C" fn(EvdiCursorMove, *mut c_void)>,
    ddcci_data_handler: Option<extern "C" fn(EvdiDdcciData, *mut c_void)>,
    user_data: *mut c_void,
}

#[link(name = "evdi")]
unsafe extern "C" {
    /// 指定した `/dev/dri/cardX` が EVDI device か、かつ利用可能かを調べる。
    ///
    /// 戻り値は `evdi_device_status`: `AVAILABLE` / `UNRECOGNIZED` / `NOT_PRESENT`。
    fn evdi_check_device(device: c_int) -> c_int;

    /// 指定した `/dev/dri/cardX` を EVDI device として開く。
    ///
    /// `libevdi` と kernel module の互換性確認もここで行われ、失敗時は `NULL` が返る。
    fn evdi_open(device: c_int) -> EvdiHandle;

    /// kernel module に新しい EVDI card node を作成させる旧 API。
    ///
    /// docs では pre v1.9.0 API とされるが、Ubuntu 24.04 の `libevdi` 1.14 でも公開されている。
    fn evdi_add_device() -> c_int;

    /// `evdi_open` で得た handle を閉じる。
    ///
    /// 以後、その handle は使えない。
    fn evdi_close(handle: EvdiHandle);

    /// EVDI device と Linux DRM subsystem の接続を作る。
    ///
    /// 接続により hotplug event が発生し、OS から追加モニタとして見えるようになる。
    /// `edid` は kernel に提示するモニタ EDID、`sku_area_limit` は最大 pixel area。
    fn evdi_connect(handle: EvdiHandle, edid: *const u8, edid_length: c_uint, sku_area_limit: u32);

    /// EVDI device と DRM subsystem の接続を切る。
    ///
    /// docs 上は unplug event が処理され、OS からはモニタが外れた状態になる。
    fn evdi_disconnect(handle: EvdiHandle);

    /// クライアント側で確保した framebuffer 領域を `libevdi` に登録する。
    ///
    /// この関数自体は frame 用メモリを確保しない。`buffer.buffer` の寿命は呼び出し側が保つ。
    fn evdi_register_buffer(handle: EvdiHandle, buffer: EvdiBuffer);

    /// 登録済み buffer id を `libevdi` から解除する。
    ///
    /// この関数自体は frame 用メモリを解放しない。`Vec` の破棄は Rust 側の責任。
    fn evdi_unregister_buffer(handle: EvdiHandle, buffer_id: c_int);

    /// 登録済み buffer に対する画面更新を要求する。
    ///
    /// `true` の場合は直後に `evdi_grab_pixels` できる。
    /// `false` の場合は `update_ready` event を待つ。
    fn evdi_request_update(handle: EvdiHandle, buffer_id: c_int) -> bool;

    /// 直近の update request に対応する pixel data と dirty rects を取得する。
    ///
    /// `rects` は配列先頭への pointer、`num_rects` は入出力値。
    /// 失敗や mode change 時は 0 rect になり得る。
    fn evdi_grab_pixels(handle: EvdiHandle, rects: *mut EvdiRect, num_rects: *mut c_int);

    /// EVDI event fd が readable になった後に呼び、`event_context` の callback へ通知を dispatch する。
    ///
    /// mode change、update ready、DPMS、CRTC state などがここで handler に渡る。
    fn evdi_handle_events(handle: EvdiHandle, event_context: *mut EvdiEventContext);

    /// kernel module からの event 到着を監視するための fd を返す。
    ///
    /// docs では `evdi_selectable` と呼ばれ、readable になったら `evdi_handle_events` を呼ぶ。
    fn evdi_get_event_ready(handle: EvdiHandle) -> c_int;
}

pub struct EvdiDisplay {
    device: i32,
    receiver: Receiver<EvdiEvent>,
    stop_flag: Arc<AtomicBool>,
    worker: Option<JoinHandle<()>>,
}

impl fmt::Debug for EvdiDisplay {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("EvdiDisplay")
            .field("device", &self.device)
            .field("worker_running", &self.worker.is_some())
            .finish_non_exhaustive()
    }
}

impl EvdiDisplay {
    pub fn create(config: &VirtualDisplayConfig) -> Result<(Self, String), String> {
        ensure_module_loaded()?;
        let device = find_available_device().or_else(|| {
            let added = unsafe { evdi_add_device() };
            log::info!("evdi_add_device returned {added}");
            wait_for_available_device()
        });
        let device = device.ok_or_else(|| "利用可能な EVDI device が見つかりません".to_owned())?;

        let handle = unsafe { evdi_open(device) };
        if handle.is_null() {
            return Err(format!("EVDI device {device} を開けません"));
        }

        let edid = read_edid().map_err(|message| {
            unsafe { evdi_close(handle) };
            message
        })?;
        unsafe {
            evdi_connect(
                handle,
                edid.as_ptr(),
                edid.len() as c_uint,
                config.width.saturating_mul(config.height),
            );
        }

        let (sender, receiver) = mpsc::channel();
        let stop_flag = Arc::new(AtomicBool::new(false));
        let worker_stop = Arc::clone(&stop_flag);
        let worker_config = config.clone();
        let worker_handle = EvdiWorkerHandle(handle);
        let worker = thread::spawn(move || {
            run_worker_thread(device, worker_handle, worker_config, sender, worker_stop);
        });

        let summary = format!(
            "EVDI device {device} を接続しました: {}x{} @ {}Hz",
            config.width, config.height, config.refresh_rate
        );
        Ok((
            Self {
                device,
                receiver,
                stop_flag,
                worker: Some(worker),
            },
            summary,
        ))
    }

    pub fn drain_events(&mut self) -> Vec<EvdiEvent> {
        let mut events = Vec::new();
        while let Ok(event) = self.receiver.try_recv() {
            events.push(event);
        }
        events
    }
}

impl Drop for EvdiDisplay {
    fn drop(&mut self) {
        log::info!("stopping EVDI device {}", self.device);
        self.stop_flag.store(true, Ordering::Relaxed);
        if let Some(worker) = self.worker.take() {
            if let Err(error) = worker.join() {
                log::error!("EVDI worker join failed: {error:?}");
            }
        }
    }
}

#[derive(Debug)]
pub struct CapturedFrame {
    pub size: [usize; 2],
    pub rgba: Vec<u8>,
    pub captured_at: Instant,
    pub request_latency: Duration,
    pub grab_duration: Duration,
    pub convert_duration: Duration,
}

#[derive(Debug)]
pub enum EvdiEvent {
    Status(String),
    Frame(CapturedFrame),
    Error(String),
    Stopped,
}

#[derive(Clone, Copy)]
struct EvdiWorkerHandle(EvdiHandle);

// SAFETY: libevdi の handle は worker thread に一度だけ移動し、その後は
// worker thread 内だけで使う。UI thread には raw handle を戻さず、停止時は
// stop_flag 経由で worker に cleanup させる。
unsafe impl Send for EvdiWorkerHandle {}

fn run_worker_thread(
    device: i32,
    handle: EvdiWorkerHandle,
    config: VirtualDisplayConfig,
    sender: Sender<EvdiEvent>,
    stop_flag: Arc<AtomicBool>,
) {
    if let Err(message) = run_frame_worker(device, handle, config, sender.clone(), stop_flag) {
        log::error!("{message}");
        let _ = sender.send(EvdiEvent::Error(message));
        cleanup_handle(device, handle.0);
        let _ = sender.send(EvdiEvent::Stopped);
    }
}

fn run_frame_worker(
    device: i32,
    handle: EvdiWorkerHandle,
    config: VirtualDisplayConfig,
    sender: Sender<EvdiEvent>,
    stop_flag: Arc<AtomicBool>,
) -> Result<(), String> {
    let handle = handle.0;
    let event_fd = unsafe { evdi_get_event_ready(handle) };
    if event_fd < 0 {
        return Err("EVDI event fd を取得できません".to_owned());
    }

    let mut event_state = WorkerEventState::default();
    let mut event_context = EvdiEventContext {
        dpms_handler: Some(dpms_handler),
        mode_changed_handler: Some(mode_changed_handler),
        update_ready_handler: Some(update_ready_handler),
        crtc_state_handler: Some(crtc_state_handler),
        cursor_set_handler: None,
        cursor_move_handler: None,
        ddcci_data_handler: None,
        user_data: (&mut event_state as *mut WorkerEventState).cast(),
    };
    let mut registered: Option<RegisteredBuffer> = None;
    let mut update_requested = false;
    let mut update_requested_at: Option<Instant> = None;
    let mut last_format = DRM_FORMAT_XRGB8888;

    sender
        .send(EvdiEvent::Status("EVDI framebuffer 待機中".to_owned()))
        .ok();

    while !stop_flag.load(Ordering::Relaxed) {
        if let Some(mode) = event_state.take_mode() {
            if mode.width > 0 && mode.height > 0 {
                last_format = mode.pixel_format;
                let width = mode.width as usize;
                let height = mode.height as usize;
                if registered
                    .as_ref()
                    .is_none_or(|buffer| buffer.width != width || buffer.height != height)
                {
                    if registered.is_some() {
                        unsafe { evdi_unregister_buffer(handle, BUFFER_ID) };
                    }
                    registered = Some(RegisteredBuffer::new(handle, BUFFER_ID, width, height)?);
                }
                update_requested = false;
                update_requested_at = None;
                sender
                    .send(EvdiEvent::Status(format!(
                        "EVDI capture: {width}x{height} @ {}Hz / {}",
                        mode.refresh_rate,
                        format_name(mode.pixel_format)
                    )))
                    .ok();
            }
        }

        if registered.is_none() {
            registered = Some(RegisteredBuffer::new(
                handle,
                BUFFER_ID,
                config.width as usize,
                config.height as usize,
            )?);
            sender
                .send(EvdiEvent::Status(format!(
                    "EVDI capture: {}x{} の初期 buffer を登録",
                    config.width, config.height
                )))
                .ok();
        }

        if event_state.take_update_ready() {
            update_requested = false;
            let request_latency = update_requested_at
                .take()
                .map(|requested_at| requested_at.elapsed())
                .unwrap_or_default();
            if let Some(buffer) = registered.as_mut() {
                grab_and_send_frame(handle, buffer, last_format, request_latency, &sender);
            }
        }

        if !update_requested {
            let requested_at = Instant::now();
            let ready_now = unsafe { evdi_request_update(handle, BUFFER_ID) };
            if ready_now {
                if let Some(buffer) = registered.as_mut() {
                    grab_and_send_frame(
                        handle,
                        buffer,
                        last_format,
                        requested_at.elapsed(),
                        &sender,
                    );
                }
                continue;
            }
            update_requested = true;
            update_requested_at = Some(requested_at);
        }

        if poll_event_fd(event_fd, 16)? {
            unsafe {
                evdi_handle_events(handle, &mut event_context);
            }
        }
    }

    if registered.is_some() {
        unsafe { evdi_unregister_buffer(handle, BUFFER_ID) };
    }
    cleanup_handle(device, handle);
    let _ = sender.send(EvdiEvent::Stopped);
    Ok(())
}

fn cleanup_handle(device: i32, handle: EvdiHandle) {
    log::info!("disconnecting EVDI device {device}");
    unsafe {
        evdi_disconnect(handle);
        evdi_close(handle);
    }
}

fn poll_event_fd(fd: i32, timeout_ms: i32) -> Result<bool, String> {
    let mut poll_fd = libc::pollfd {
        fd,
        events: libc::POLLIN,
        revents: 0,
    };
    let result = unsafe { libc::poll(&mut poll_fd, 1, timeout_ms) };
    if result < 0 {
        let error = std::io::Error::last_os_error();
        if error.kind() == std::io::ErrorKind::Interrupted {
            return Ok(false);
        }
        return Err(format!("EVDI event poll に失敗しました: {error}"));
    }
    Ok(result > 0 && (poll_fd.revents & libc::POLLIN) != 0)
}

fn grab_and_send_frame(
    handle: EvdiHandle,
    buffer: &mut RegisteredBuffer,
    pixel_format: u32,
    request_latency: Duration,
    sender: &Sender<EvdiEvent>,
) {
    let mut rect_count = buffer.rects.len() as c_int;
    let grab_started_at = Instant::now();
    unsafe {
        evdi_grab_pixels(handle, buffer.rects.as_mut_ptr(), &mut rect_count);
    }
    let captured_at = Instant::now();
    let grab_duration = captured_at.duration_since(grab_started_at);
    if rect_count <= 0 {
        return;
    }

    let convert_started_at = Instant::now();
    let rgba = convert_to_rgba(&buffer.pixels, pixel_format);
    let frame = CapturedFrame {
        size: [buffer.width, buffer.height],
        rgba,
        captured_at,
        request_latency,
        grab_duration,
        convert_duration: convert_started_at.elapsed(),
    };
    let _ = sender.send(EvdiEvent::Frame(frame));
}

fn convert_to_rgba(source: &[u8], pixel_format: u32) -> Vec<u8> {
    let mut rgba = Vec::with_capacity(source.len());
    // SAFETY: capacity は source.len() 分確保済みで、下の loop は
    // chunks_exact(4) ごとに必ず 4 bytes 書き込む。EVDI buffer は 32bpp 前提で
    // BYTES_PER_PIXEL は 4 なので、実際に初期化される長さと set_len が一致する。
    unsafe {
        rgba.set_len(source.len());
    }

    for index in (0..source.len()).step_by(BYTES_PER_PIXEL) {
        let src = &source[index..index + BYTES_PER_PIXEL];
        let dst = &mut rgba[index..index + BYTES_PER_PIXEL];
        match pixel_format {
            DRM_FORMAT_XBGR8888 => {
                dst[0] = src[0];
                dst[1] = src[1];
                dst[2] = src[2];
                dst[3] = 255;
            }
            DRM_FORMAT_ABGR8888 => {
                dst[0] = src[0];
                dst[1] = src[1];
                dst[2] = src[2];
                dst[3] = src[3];
            }
            DRM_FORMAT_ARGB8888 => {
                dst[0] = src[2];
                dst[1] = src[1];
                dst[2] = src[0];
                dst[3] = src[3];
            }
            DRM_FORMAT_XRGB8888 => {
                dst[0] = src[2];
                dst[1] = src[1];
                dst[2] = src[0];
                dst[3] = 255;
            }
            _ => {
                dst[0] = src[2];
                dst[1] = src[1];
                dst[2] = src[0];
                dst[3] = 255;
            }
        }
    }
    rgba
}

struct RegisteredBuffer {
    id: i32,
    width: usize,
    height: usize,
    pixels: Vec<u8>,
    rects: Vec<EvdiRect>,
}

impl RegisteredBuffer {
    fn new(handle: EvdiHandle, id: i32, width: usize, height: usize) -> Result<Self, String> {
        let byte_len = width
            .checked_mul(height)
            .and_then(|pixels| pixels.checked_mul(BYTES_PER_PIXEL))
            .ok_or_else(|| "EVDI buffer size が大きすぎます".to_owned())?;
        let stride = width
            .checked_mul(BYTES_PER_PIXEL)
            .ok_or_else(|| "EVDI buffer stride が大きすぎます".to_owned())?;
        if width > c_int::MAX as usize
            || height > c_int::MAX as usize
            || stride > c_int::MAX as usize
        {
            return Err("EVDI buffer dimension が大きすぎます".to_owned());
        }

        let mut buffer = Self {
            id,
            width,
            height,
            pixels: vec![0; byte_len],
            rects: vec![EvdiRect::default(); MAX_DIRTY_RECTS],
        };
        // SAFETY: libevdi へ渡す pointers は buffer が所有する Vec の内部領域を指す。
        // 登録後は Vec を resize せず、同じ worker thread 内で unregister してから
        // RegisteredBuffer を破棄する前提で有効性を保つ。
        let evdi_buffer = EvdiBuffer {
            id,
            buffer: buffer.pixels.as_mut_ptr().cast(),
            width: width as c_int,
            height: height as c_int,
            stride: stride as c_int,
            rects: buffer.rects.as_mut_ptr(),
            rect_count: buffer.rects.len() as c_int,
        };
        unsafe {
            evdi_register_buffer(handle, evdi_buffer);
        }
        log::info!("registered EVDI buffer {id}: {width}x{height}");
        Ok(buffer)
    }
}

impl Drop for RegisteredBuffer {
    fn drop(&mut self) {
        log::debug!("dropping EVDI buffer {}", self.id);
    }
}

#[derive(Default)]
struct WorkerEventState {
    mode: Option<EvdiMode>,
    update_ready: bool,
    dpms_mode: Option<i32>,
    crtc_state: Option<i32>,
}

impl WorkerEventState {
    fn take_mode(&mut self) -> Option<EvdiMode> {
        self.mode.take()
    }

    fn take_update_ready(&mut self) -> bool {
        let ready = self.update_ready;
        self.update_ready = false;
        ready
    }
}

extern "C" fn dpms_handler(dpms_mode: c_int, user_data: *mut c_void) {
    if let Some(state) = event_state(user_data) {
        state.dpms_mode = Some(dpms_mode);
    }
}

extern "C" fn mode_changed_handler(mode: EvdiMode, user_data: *mut c_void) {
    if let Some(state) = event_state(user_data) {
        state.mode = Some(mode);
    }
}

extern "C" fn update_ready_handler(_buffer_to_be_updated: c_int, user_data: *mut c_void) {
    if let Some(state) = event_state(user_data) {
        state.update_ready = true;
    }
}

extern "C" fn crtc_state_handler(crtc_state: c_int, user_data: *mut c_void) {
    if let Some(state) = event_state(user_data) {
        state.crtc_state = Some(crtc_state);
    }
}

fn event_state(user_data: *mut c_void) -> Option<&'static mut WorkerEventState> {
    if user_data.is_null() {
        return None;
    }
    // SAFETY: user_data には run_frame_worker 内の WorkerEventState への pointer だけを渡す。
    // libevdi は evdi_handle_events 呼び出し中に同じ worker thread で callback を呼ぶため、
    // この参照は callback 処理中だけ有効な一時参照として扱う。
    Some(unsafe { &mut *user_data.cast::<WorkerEventState>() })
}

pub fn probe() -> Result<String, String> {
    let module_state = if Path::new("/sys/module/evdi").exists() {
        "ロード済み"
    } else {
        "未ロード"
    };
    let devices = list_evdi_connectors();
    Ok(format!(
        "evdi: {module_state}, connector: {}",
        if devices.is_empty() {
            "未検出".to_owned()
        } else {
            devices.join(", ")
        }
    ))
}

fn ensure_module_loaded() -> Result<(), String> {
    if Path::new("/sys/module/evdi").exists() && find_available_device().is_some() {
        return Ok(());
    }

    run_privileged_shell(
        "evdi module load",
        r#"
set -eu
modprobe evdi initial_device_count=1
"#,
    )
}

fn find_available_device() -> Option<i32> {
    (0..16).find(|device| unsafe { evdi_check_device(*device) } == EVDI_AVAILABLE)
}

fn wait_for_available_device() -> Option<i32> {
    for _ in 0..20 {
        if let Some(device) = find_available_device() {
            return Some(device);
        }
        thread::sleep(Duration::from_millis(50));
    }
    None
}

fn read_edid() -> Result<Vec<u8>, String> {
    let entries = fs::read_dir("/sys/class/drm")
        .map_err(|error| format!("EDID 探索に失敗しました: {error}"))?;
    for entry in entries.flatten() {
        let name = entry.file_name().to_string_lossy().to_string();
        if !name.contains('-') {
            continue;
        }
        let edid_path = entry.path().join("edid");
        let Ok(edid) = fs::read(edid_path) else {
            continue;
        };
        if edid.len() >= 128 {
            return Ok(edid);
        }
    }
    Err("利用できる EDID が見つかりません".to_owned())
}

fn list_evdi_connectors() -> Vec<String> {
    let Ok(entries) = fs::read_dir("/sys/class/drm") else {
        return Vec::new();
    };

    let mut connectors = entries
        .flatten()
        .filter_map(|entry| {
            let name = entry.file_name().to_string_lossy().to_string();
            let target = fs::read_link(entry.path()).ok()?;
            if !target.to_string_lossy().contains("/evdi.") || !name.contains('-') {
                return None;
            }
            let status = fs::read_to_string(entry.path().join("status"))
                .unwrap_or_else(|_| "unknown".to_owned())
                .trim()
                .to_owned();
            let enabled = fs::read_to_string(entry.path().join("enabled"))
                .unwrap_or_else(|_| "unknown".to_owned())
                .trim()
                .to_owned();
            Some(format!("{name} [{status} / {enabled}]"))
        })
        .collect::<Vec<_>>();
    connectors.sort();
    connectors
}

fn run_privileged_shell(label: &str, script: &str) -> Result<(), String> {
    let output = if Path::new("/usr/bin/pkexec").exists() {
        Command::new("pkexec")
            .args(["sh", "-c", script])
            .output()
            .map_err(|error| {
                let message = format!("pkexec を起動できません: {error}");
                log::error!("{message}");
                message
            })?
    } else {
        Command::new("sh")
            .args(["-c", script])
            .output()
            .map_err(|error| {
                let message = format!("sh を起動できません: {error}");
                log::error!("{message}");
                message
            })?
    };

    if output.status.success() {
        Ok(())
    } else {
        Err(format_command_error(label, &output))
    }
}

fn format_command_error(command: &str, output: &std::process::Output) -> String {
    let stderr = String::from_utf8_lossy(&output.stderr).trim().to_owned();
    let stdout = String::from_utf8_lossy(&output.stdout).trim().to_owned();

    let message = if !stderr.is_empty() {
        format!("{command} failed: {stderr}")
    } else if !stdout.is_empty() {
        format!("{command} failed: {stdout}")
    } else {
        format!("{command} failed: status {}", output.status)
    };
    log::error!("{message}");
    message
}

fn format_name(pixel_format: u32) -> &'static str {
    match pixel_format {
        DRM_FORMAT_XRGB8888 => "XRGB8888",
        DRM_FORMAT_XBGR8888 => "XBGR8888",
        DRM_FORMAT_ARGB8888 => "ARGB8888",
        DRM_FORMAT_ABGR8888 => "ABGR8888",
        _ => "unknown format",
    }
}
