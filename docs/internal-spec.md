# Ext Display Host 内部仕様

この文書は、`host/` の Rust アプリが Linux/Wayland 上で仮想拡張ディスプレイを作り、その画面をブラウザへ WebRTC 配信するまでの内部構造を説明する。

説明対象は、EVDI/libevdi で仮想 display を作成し、取得した framebuffer を egui preview と WebRTC 配信へ渡すホスト実装である。

## 前提知識

**DRM/KMS**  
Linux の display subsystem である。DRM device は `/dev/dri/cardN` として見え、KMS connector は OS や compositor が「接続されたモニタ」として扱う出力である。

**Wayland compositor**  
GNOME Shell などの display server である。アプリは直接全画面を読まず、compositor が管理する出力へ描画する。仮想モニタも compositor から見える connector として提示する必要がある。

**EVDI**  
Extensible Virtual Display Interface の略で、DisplayLink 系で使われる Linux kernel module と user-space library である。このアプリでは、OS に仮想 monitor connector を提示し、libevdi でその framebuffer 更新を取得するために使う。

**framebuffer**  
画面 1 枚分の pixel 配列である。EVDI からは DRM format の 32bpp buffer と dirty rect が得られ、アプリ内では RGBA 8bit に正規化して扱う。

**dirty rect**  
前回から更新された矩形領域である。EVDI は `evdi_grab_pixels` で更新矩形数を返す。現在の実装は dirty rect がある場合に frame 全体を RGBA へ変換して downstream へ流す。

**RGBA / I420**  
RGBA は 1 pixel 4 byte の表示・転送しやすい形式である。I420 は YUV 4:2:0 の planar format で、多くの video encoder に入力しやすい。現在は EVDI から RGBA に変換し、GStreamer の `videoconvert` で I420 に変換してから H.264 encoder へ渡す。

**H.264 / RTP / WebRTC**  
H.264 は video codec、RTP はリアルタイム media packet の transport format、WebRTC はブラウザ間またはアプリとブラウザ間で低遅延 media を送るための仕組みである。現在の配信は H.264 を RTP payload 化し、GStreamer `webrtcbin` でブラウザへ送る。

**SDP / ICE**  
SDP は codec や media direction を交換するための記述、ICE は通信経路候補を交換する仕組みである。このアプリは Axum WebSocket で SDP/ICE を signaling する。

**PTS**  
Presentation Timestamp の略で、video frame をいつ表示するべきかを示す timestamp である。現在の実装は stream session 開始からの経過時間を PTS として `appsrc` buffer に設定する。

## 全体構成

```text
Wayland compositor
  |
  | 仮想 monitor へ描画
  v
EVDI kernel module
  |
  | libevdi: event fd / callbacks / grab_pixels
  v
EVDI worker thread
  |
  | EvdiEvent::Frame(CapturedFrame { RGBA, size, captured_at })
  v
display dispatcher thread
  |                         |
  | UI snapshot             | latest frame source
  v                         v
egui preview            stream push worker
                            |
                            | 60fps tick, latest frame 再送
                            v
GStreamer appsrc -> videoconvert -> x264enc -> rtph264pay -> webrtcbin
                            |
                            | RTP/H.264 over WebRTC
                            v
browser video element
                            |
                            | requestVideoFrameCallback / WebRTC stats
                            v
profile JSONL
```

アプリは UI の repaint を映像配信の駆動源にしない。EVDI capture、event drain、stream push は background thread で進む。これにより、ホスト GUI が他のウィンドウの裏に隠れて repaint が減っても、ブラウザ配信は継続する。

## 主要ファイル

`host/src/main.rs` は process entrypoint である。logger、profile collector、egui/eframe の起動を行う。

`host/src/app.rs` は UI と全体制御である。`HostApp` が `VirtualDisplayTest`、`StreamController`、任意の `ControlEndpoint` を所有する。

`host/src/display.rs` はアプリ側の仮想ディスプレイ状態管理である。EVDI worker からの event を dispatcher thread で drain し、UI preview 用 snapshot と配信用 latest frame を更新する。

`host/src/evdi.rs` は libevdi FFI と EVDI capture worker である。仮想 display の接続、buffer 登録、event handling、pixel format 変換、cursor 合成を担当する。

`host/src/stream.rs` は WebRTC 配信である。GStreamer pipeline、push worker、HTTP/WebSocket signaling server、browser metrics endpoint を持つ。

`host/src/control.rs` は localhost 限定の自動操作 API である。GUI と同じ start/stop 操作を外部から叩けるようにする。

`host/src/profile.rs` は軽量 profile collector である。実行中の span/counter/sample を JSONL に定期出力する。

## thread と責務

| thread | 主な所有物 | 責務 |
| --- | --- | --- |
| UI thread | `HostApp` | egui 表示、ボタン操作、control command の適用、status 更新 |
| EVDI worker | libevdi handle | EVDI event fd を poll し、callback 処理、framebuffer grab、RGBA 変換を行う |
| display dispatcher | `EvdiDisplay` への lock | EVDI event を drain し、UI snapshot と `frame_source` を更新する |
| stream push worker | `GstSession` lock, `frame_source` | 固定周期で latest frame を `appsrc` へ push する |
| stream server | Tokio/Axum | browser HTML、WebSocket signaling、browser metrics 受信 |
| control server | Tokio/Axum | localhost HTTP API から UI thread へ command を渡す |
| profile writer | `Profiler` | interval ごとに metrics を JSONL へ flush する |

lock の粒度は小さく保つ設計である。pixel 本体は `Arc<[u8]>` で共有し、frame clone で巨大 buffer copy が起きないようにしている。

## 起動と停止

### アプリ起動

1. `main.rs` が `profile::init()` を呼ぶ。
2. eframe が `HostApp` を作る。
3. `HostApp::step()` が初回だけ control API と autostart を確認する。
4. `EXT_DISPLAY_AUTOSTART=1` の場合は display を開始する。
5. `EXT_DISPLAY_AUTOSTREAM=1` かつ display が起動中/動作中の場合は stream を開始する。

### 仮想 display 開始

`VirtualDisplayTest::start()` は `EvdiDisplay::create()` を呼び、成功すると dispatcher thread を起動する。

EVDI の visible monitor は libevdi handle の lifetime に依存する。`evdi_connect()` 後は GNOME/Wayland compositor から外部 monitor として見える。停止時は `evdi_disconnect()` と `evdi_close()` により消える。kernel module unload は通常の cleanup 手段ではない。

### 仮想 display 停止

`VirtualDisplayTest::stop()` は dispatcher を止め、`EvdiDisplay` を drop する。`EvdiDisplay::drop()` は EVDI worker に stop flag を立てて join する。worker は buffer unregister、`evdi_disconnect()`、`evdi_close()` を実行する。

停止時は `frame_source` も `None` に戻す。stream が active のまま display が止まった場合、`HostApp::step()` が stream を停止する。

### stream 開始

`StreamController::start()` は GStreamer を初期化し、`GstSession` と stream push worker と Axum server を作る。server は `0.0.0.0:8787` を優先して bind し、使用中なら OS 自動割当 port に fallback する。表示 URL には LAN IPv4 を優先して使う。

control API は安全のため localhost bind のままである。

### stream 停止

`StreamController::stop()` は mode を disabled にし、push worker と server を drop し、pipeline を `Null` にする。`webrtcbin` の request pad も release する。

## EVDI capture の詳細

### device discovery

`EvdiDisplay::create()` は EVDI module を確認し、利用可能な EVDI card を探す。見つからない場合は `evdi_add_device()` を試し、一定時間待って利用可能 device を再探索する。

運用時は `modprobe evdi initial_device_count=1` により、事前に `/dev/dri/cardN` と EVDI connector が存在する状態を作る。アプリは利用可能な EVDI card を探し、必要に応じて `evdi_add_device()` による追加も試みる。

### connect と EDID

EVDI へ EDID を渡して `evdi_connect()` する。EDID は OS/compositor に対して monitor 能力を示すための data である。`VirtualDisplayConfig` の width/height/refresh_rate は初期設定と pipeline caps に使われるが、実際の mode は compositor から `mode_changed` event として通知される場合がある。

### worker event loop

EVDI worker は次の流れを繰り返す。

1. `evdi_get_event_ready()` で得た fd を `poll()` する。
2. readable になったら `evdi_handle_events()` を呼ぶ。
3. libevdi callback が同じ worker thread 上で呼ばれ、`WorkerEventState` に mode/update/cursor state を記録する。
4. mode が変わった場合は capture buffer を登録し直す。
5. `evdi_request_update()` で buffer 更新を要求する。
6. update ready になったら `evdi_grab_pixels()` で dirty rect と pixel を取得する。
7. dirty rect がある場合、buffer 全体を RGBA へ変換して `CapturedFrame` を作る。
8. cursor event がある場合、直近の base frame に cursor を合成した frame を送る。

`evdi_request_update()` はすぐに ready を返すこともある。その場合は event fd を待たずに grab へ進む。

### buffer 管理

`RegisteredBuffer` は libevdi に登録する 32bpp pixel buffer を所有する。EVDI はこの buffer へ書き込む。mode change により width/height が変わった場合は古い buffer を unregister し、新しい size で登録する。

stream pipeline の caps は固定 size で作られる。最初の frame 前に capture size が想定と違った場合だけ pipeline を作り直す。配信開始後の動的 resize は未対応で、frame size mismatch として扱う。

### pixel format 変換

EVDI/DRM の 32bpp format は `XRGB8888`、`XBGR8888`、`ARGB8888`、`ABGR8888` などがあり得る。アプリ内部は RGBA へ統一する。

`XRGB` 系は alpha を 255 として扱う。変換は 4 byte word 単位で行い、alignment を仮定しないため unaligned read/write を使う。

### cursor 合成

EVDI cursor event は framebuffer 本体と別に来る。cursor image と cursor position を受け取り、表示用 frame に software 合成する。

cursor の座標は hot spot 基準なので、描画原点は `position - hot` で求める。alpha は straight alpha として RGB に合成し、出力 alpha は不透明にする。

## display handoff と preview

EVDI worker は `EventQueue` に `EvdiEvent` を push する。`EventQueue` は frame/status を最新値へ畳み込む。古い frame を溜めると遅延が増えるため、配信用途では latest-only が重要である。

display dispatcher は `EvdiDisplay::drain_events()` を呼び、次の 2 系統へ反映する。

1. UI preview 用の `DisplaySnapshot`
2. 配信用の `frame_source: Arc<Mutex<Option<CapturedFrame>>>`

UI thread は `sync_from_shared()` で snapshot を取り込み、preview texture を更新する。preview は `PREVIEW_TARGET_FPS=15`、長辺 `PREVIEW_MAX_SIDE=960` に throttle/downscale される。これは UI 表示負荷を抑えるためであり、配信 frame には影響しない。

## WebRTC 配信の詳細

### latest-frame push

stream push worker は UI repaint と独立して固定周期で動く。現在の上限は `MAX_STREAM_FPS=60` で、display config の refresh rate を 1..60 に clamp した値が pipeline fps になる。

push worker は毎 tick で `frame_source` を読む。新しい capture frame が来ていない場合でも、直近 frame を再送する。これは WebRTC の video clock を止めないためである。古い frame の queue は持たないため、browser 側が一時的に遅れても backlog による遅延増加を起こしにくい。

### GStreamer pipeline

現在の pipeline は概念的に次の構成である。

```text
appsrc(RGBA, live, leaky)
  -> queue(leaky downstream, max 1 buffer)
  -> videoconvert(RGBA -> I420)
  -> x264enc(H.264 constrained-baseline, zerolatency, ultrafast)
  -> rtph264pay(payload type 120)
  -> webrtcbin(sendonly)
```

主な低遅延設定は次の通りである。

| 要素 | 設定 | 意味 |
| --- | --- | --- |
| `appsrc` | `is-live=true`, `block=false`, `format=time` | live source として扱い、push 側を詰まらせにくくする |
| `appsrc` | `max-buffers=1`, `leaky-type=downstream` | downstream が遅いとき古い frame を捨てる |
| `queue` | `max-size-buffers=1`, `leaky=downstream` | encode 前に queue を溜めない |
| `videoconvert` | `n-threads=4` | RGBA から I420 への変換を並列化する |
| `x264enc` | `tune=zerolatency`, `speed-preset=ultrafast` | 圧縮効率より遅延と速度を優先する |
| `x264enc` | `bframes=0`, `rc-lookahead=0`, `sync-lookahead=0` | 未来 frame 待ちを避ける |
| `x264enc` | `key-int-max=fps`, `vbv-buf-capacity=100` | おおむね 1 秒ごとに keyframe、短い VBV buffer |
| `rtph264pay` | `config-interval=1`, `aggregate-mode=zero-latency` | SPS/PPS を定期送信し、低遅延 packet 化する |
| `webrtcbin` | `bundle-policy=max-bundle`, `latency=0` | WebRTC 側の遅延を最小寄りにする |

bitrate は現在 `8 Mbps` である。画面全体で細かい差分が発生し続ける内容は、software encoder に強い負荷をかける。

### buffer timestamp

`GstSession::push_frame()` は `CapturedFrame.rgba` を `gst::Buffer::from_slice(Arc<[u8]>)` で包む。pixel 本体の追加 copy は避ける。PTS は `GstSession.started_at.elapsed()`、duration は `1 / fps` に設定する。

capture timestamp ではなく stream session timestamp を PTS に使うため、同じ capture frame を再送しても media clock は進む。これにより静止画面でも browser 側 video pipeline が止まりにくい。

### signaling

stream server は browser client に HTML を返し、`/ws` で WebSocket signaling を行う。

接続時の流れは次の通りである。

1. browser が page を開く。
2. JavaScript が `RTCPeerConnection` を作る。
3. WebSocket で SDP offer/answer と ICE candidate を交換する。
4. host 側 `GstSession` は `webrtcbin` の sink pad transceiver を sendonly に設定する。
5. `webrtcbin` が RTP/H.264 を browser へ送る。
6. browser は `ontrack` で受け取った stream を `<video>` の `srcObject` に設定する。

browser 再接続時は `reset_peer()` で pipeline を作り直す。これは `webrtcbin` の peer state を残さないためである。

### browser 側 metrics

HTML client は `requestVideoFrameCallback` と `RTCPeerConnection.getStats()` を使い、1 秒ごとに `/browser-metrics` へ metrics を POST する。

主な観測点は次の通りである。

| metric | 見る問題 |
| --- | --- |
| `browser.video_frame_callbacks_delta` | 実際に video element が描画 callback を受けた frame 数 |
| `browser.render_fps` | browser 側 render 周期 |
| `browser.frames_per_second` | WebRTC inbound stats の decoder FPS |
| `browser.dropped_frames_delta` | browser 側 drop |
| `browser.freeze_count_delta` | browser が検知した freeze |
| `browser.jitter_ms` | RTP jitter |
| `browser.jitter_buffer_delay_per_frame_ms` | jitter buffer での平均待ち |
| `browser.media_pipeline_latency_ms` | host session clock と browser media time の差 |
| `browser.canvas_luma` / `browser.black_frame` | 黒画面検知 |
| `browser.video_width` / `browser.video_height` | 受信映像の解像度 |

`requestVideoFrameCallback` の per-period counter は 1 秒ごとに reset される。そのため UI 上で vfc 表示が reset されること自体は正常である。解像度表示が同じ周期で変化して見える場合は、browser metrics の採取周期や video metadata 更新の見え方と混同していないか、または stream pipeline の frame size mismatch/reset が起きていないかを profile と log で確認する。

## control API

`EXT_DISPLAY_CONTROL=1` のとき、`host/src/control.rs` が localhost HTTP API を起動する。default port は `8790` である。

endpoint は次の通りである。

| endpoint | method | 動作 |
| --- | --- | --- |
| `/status` | GET | display/stream/frame size などの状態取得 |
| `/display/start` | POST | GUI の display start 相当 |
| `/display/stop` | POST | stream stop 後に display stop |
| `/stream/start` | POST | display が起動中/動作中なら stream start |
| `/stream/stop` | POST | stream stop |
| `/shutdown` | POST | アプリ終了 command |

control server は command を直接実行せず、`mpsc` で UI thread へ `ControlRequest` を送る。UI thread が `HostApp::handle_control_request()` で GUI 操作と同じ経路を実行し、status を返す。

## profile 機能

`EXT_DISPLAY_PROFILE=1` のときだけ `profile.rs` の collector が有効になる。出力先は default で `profiles/ext-display-*.jsonl` である。

環境変数は次の通りである。

| 変数 | default | 意味 |
| --- | --- | --- |
| `EXT_DISPLAY_PROFILE` | disabled | `1` / `true` / `yes` / `on` で有効化 |
| `EXT_DISPLAY_PROFILE_DIR` | `profiles` | JSONL 出力 directory |
| `EXT_DISPLAY_PROFILE_INTERVAL_MS` | `1000` | snapshot 出力周期。100ms 未満は無視 |

1 行の JSON は snapshot であり、`metrics` 配列に interval 内の集計が入る。`span()` は実行時間、`count()` は回数、`sample_ms()` は任意の ms 値を同じ schema に集約する。

主な host 側 metrics は次の通りである。

| prefix | 内容 |
| --- | --- |
| `evdi.*` | request/update/poll/grab/convert/cursor の時間と frame 数 |
| `display.dispatcher.*` | EVDI event drain と latest frame 更新 |
| `display.update_texture` | egui preview texture 更新 |
| `stream.source_frame.*` | latest frame 読み取り、age、changed/reused |
| `stream.push_frame.total` | appsrc push を含む stream push 全体 |
| `stream.pipeline.*` | appsrc/encoder/RTP pad を通過した buffer と interval |
| `browser.*` | browser から POST された render/decoder/jitter/black frame metrics |

カクつきや遅延を見るときは、host 側と browser 側を同時に見る。

`stream.pipeline.appsrc_src.interval` が安定し、`encoder_src.interval` や `rtp_src.interval` が跳ねる場合は encode 以降が詰まっている可能性が高い。`browser.render_fps` や `browser.video_frame_interval_ms` だけが悪い場合は browser decoder/render/jitter buffer 側を疑う。`stream.source_frame.age` が大きい場合は capture 側の更新が少ない、または compositor が画面更新を出していない状態である。

## 性能上の性質

この実装は低遅延を優先している。古い frame を queue に溜めず、latest frame を固定周期で再送し、GStreamer queue も 1 buffer leaky にしている。

現在の重い処理は主に次の 3 箇所である。

1. EVDI buffer 全体の RGBA 変換
2. RGBA から I420 への `videoconvert`
3. software `x264enc`

高解像度かつ高エントロピーな画面では software encoder が支配的になりやすい。GStreamer pipeline 内で software downscale すると、downscale 自体の CPU 負荷が追加される。配信負荷を下げる場合は、仮想ディスプレイの解像度や refresh rate を下げる方が効果を読みやすい。

## 既知の設計判断

EVDI capture は UI repaint に依存しない。ホスト GUI の表示状態と映像配信の継続性を分離するため、capture、event dispatch、stream push は background thread で進める。

stream は queue ではなく latest handoff である。画質より遅延の上限を優先するため、古い frame を捨てる。

静止画面でも latest frame を再送する。WebRTC/browser 側の media clock と decoder/render pipeline を継続させるためである。

WebRTC codec は現在 H.264 である。`x264enc` は software encoder なので CPU 負荷は高いが、低遅延設定と browser 互換性を優先している。

stream server は LAN に公開するが、control API は localhost に閉じる。映像閲覧とホスト操作ではリスクが異なるためである。

## 運用メモ

EVDI module は事前に読み込む必要がある。

```sh
sudo modprobe evdi initial_device_count=1
```

profile と control を有効にして起動する例:

```sh
EXT_DISPLAY_PROFILE=1 EXT_DISPLAY_CONTROL=1 cargo run
```

自動起動と自動配信を行う例:

```sh
EXT_DISPLAY_AUTOSTART=1 EXT_DISPLAY_AUTOSTREAM=1 cargo run --release
```

stream URL は GUI status または control API の `/status` で確認する。control API は localhost のみ、stream server は LAN address を表示する。
