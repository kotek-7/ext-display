//! 実行時 profile の軽量 collector。
//!
//! `EXT_DISPLAY_PROFILE=1` のときだけ有効になり、計測区間の count/total/max を
//! 周期的に JSONL へ出力する。通常実行時は `span` / `count` がほぼ no-op になる。
//! UI に診断表示を戻さず、後からファイルを読んで比較できる形にするための機能。

use std::collections::BTreeMap;
use std::env;
use std::fs::{self, File};
use std::io::{BufWriter, Write};
use std::path::PathBuf;
use std::sync::{
    Arc, Mutex, OnceLock,
    atomic::{AtomicU64, Ordering},
};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

static PROFILER: OnceLock<Option<Arc<Profiler>>> = OnceLock::new();

/// process-wide profiler を初期化する。
///
/// `EXT_DISPLAY_PROFILE` が `1` / `true` / `yes` / `on` のいずれかでない場合は無効。
/// 出力先は `EXT_DISPLAY_PROFILE_DIR`、周期は `EXT_DISPLAY_PROFILE_INTERVAL_MS` で変更できる。
pub fn init() {
    let enabled = env::var("EXT_DISPLAY_PROFILE")
        .ok()
        .is_some_and(|value| matches!(value.as_str(), "1" | "true" | "yes" | "on"));
    if !enabled {
        let _ = PROFILER.set(None);
        return;
    }

    let dir = env::var_os("EXT_DISPLAY_PROFILE_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("profiles"));
    let interval = env::var("EXT_DISPLAY_PROFILE_INTERVAL_MS")
        .ok()
        .and_then(|value| value.parse::<u64>().ok())
        .map(Duration::from_millis)
        .filter(|duration| *duration >= Duration::from_millis(100))
        .unwrap_or_else(|| Duration::from_secs(1));

    match Profiler::start(dir, interval) {
        Ok(profiler) => {
            log::info!("profile enabled: {}", profiler.path.display());
            let _ = PROFILER.set(Some(profiler));
        }
        Err(error) => {
            log::error!("profile init failed: {error}");
            let _ = PROFILER.set(None);
        }
    }
}

/// `name` の実行時間を `Span` の lifetime で計測する。
pub fn span(name: &'static str) -> Span {
    let profiler = active_profiler();
    let metric = profiler.as_ref().map(|profiler| profiler.metric(name));
    Span {
        start: metric.as_ref().map(|_| Instant::now()),
        metric,
    }
}

/// `name` の回数系 counter を加算する。
pub fn count(name: &'static str, value: u64) {
    if let Some(profiler) = active_profiler() {
        profiler.metric(name).count(value);
    }
}

/// `name` の millisecond 値を sample として記録する。
///
/// 出力は span と同じ `total_ms` / `avg_ms` / `max_ms` に集約される。
pub fn sample_ms(name: &'static str, value_ms: f64) {
    if let Some(profiler) = active_profiler() {
        profiler.metric(name).sample_ms(value_ms);
    }
}

fn active_profiler() -> Option<Arc<Profiler>> {
    PROFILER.get().and_then(Clone::clone)
}

pub struct Span {
    metric: Option<Arc<Metric>>,
    start: Option<Instant>,
}

impl Drop for Span {
    fn drop(&mut self) {
        if let (Some(metric), Some(start)) = (&self.metric, self.start) {
            metric.record(start.elapsed());
        }
    }
}

struct Profiler {
    path: PathBuf,
    started_at: Instant,
    metrics: Mutex<BTreeMap<&'static str, Arc<Metric>>>,
}

impl Profiler {
    fn start(dir: PathBuf, interval: Duration) -> Result<Arc<Self>, String> {
        fs::create_dir_all(&dir)
            .map_err(|error| format!("profile dir を作成できません: {error}"))?;
        let path = dir.join(format!("ext-display-{}.jsonl", unix_millis()));
        let file = File::create(&path)
            .map_err(|error| format!("profile file を作成できません: {error}"))?;
        let profiler = Arc::new(Self {
            path,
            started_at: Instant::now(),
            metrics: Mutex::new(BTreeMap::new()),
        });
        let writer_profiler = Arc::clone(&profiler);
        thread::spawn(move || {
            writer_profiler.run_writer(BufWriter::new(file), interval);
        });
        Ok(profiler)
    }

    fn metric(&self, name: &'static str) -> Arc<Metric> {
        let mut metrics = self.metrics.lock().expect("profile metric lock poisoned");
        Arc::clone(
            metrics
                .entry(name)
                .or_insert_with(|| Arc::new(Metric::default())),
        )
    }

    fn run_writer(&self, mut writer: BufWriter<File>, interval: Duration) {
        loop {
            thread::sleep(interval);
            if let Err(error) = self.write_snapshot(&mut writer) {
                log::error!("profile write failed: {error}");
                return;
            }
        }
    }

    fn write_snapshot(&self, writer: &mut BufWriter<File>) -> Result<(), String> {
        let metrics = self
            .metrics
            .lock()
            .map_err(|_| "profile metric lock poisoned".to_owned())?;
        let snapshots = metrics
            .iter()
            .filter_map(|(name, metric)| metric.take().map(|sample| (*name, sample)))
            .collect::<Vec<_>>();
        drop(metrics);

        write!(
            writer,
            "{{\"ts_ms\":{},\"uptime_ms\":{},\"metrics\":[",
            unix_millis(),
            self.started_at.elapsed().as_millis()
        )
        .map_err(|error| error.to_string())?;

        for (index, (name, sample)) in snapshots.iter().enumerate() {
            if index > 0 {
                write!(writer, ",").map_err(|error| error.to_string())?;
            }
            write!(
                writer,
                "{{\"name\":\"{}\",\"count\":{},\"total_ms\":{:.3},\"avg_ms\":{:.3},\"max_ms\":{:.3}}}",
                json_escape(name),
                sample.count,
                ns_to_ms(sample.total_ns),
                ns_to_ms(sample.total_ns / sample.count.max(1)),
                ns_to_ms(sample.max_ns)
            )
            .map_err(|error| error.to_string())?;
        }

        writeln!(writer, "]}}").map_err(|error| error.to_string())?;
        writer.flush().map_err(|error| error.to_string())
    }
}

#[derive(Default)]
struct Metric {
    count: AtomicU64,
    total_ns: AtomicU64,
    max_ns: AtomicU64,
}

impl Metric {
    fn record(&self, duration: Duration) {
        let ns = duration.as_nanos().min(u64::MAX as u128) as u64;
        self.record_ns(ns);
    }

    fn sample_ms(&self, value_ms: f64) {
        if !value_ms.is_finite() || value_ms < 0.0 {
            return;
        }
        let ns = (value_ms * 1_000_000.0).min(u64::MAX as f64) as u64;
        self.record_ns(ns);
    }

    fn record_ns(&self, ns: u64) {
        self.count.fetch_add(1, Ordering::Relaxed);
        self.total_ns.fetch_add(ns, Ordering::Relaxed);
        self.max_ns.fetch_max(ns, Ordering::Relaxed);
    }

    fn count(&self, value: u64) {
        self.count.fetch_add(value, Ordering::Relaxed);
    }

    fn take(&self) -> Option<MetricSample> {
        let count = self.count.swap(0, Ordering::Relaxed);
        if count == 0 {
            return None;
        }
        Some(MetricSample {
            count,
            total_ns: self.total_ns.swap(0, Ordering::Relaxed),
            max_ns: self.max_ns.swap(0, Ordering::Relaxed),
        })
    }
}

struct MetricSample {
    count: u64,
    total_ns: u64,
    max_ns: u64,
}

fn unix_millis() -> u128 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis()
}

fn ns_to_ms(ns: u64) -> f64 {
    ns as f64 / 1_000_000.0
}

fn json_escape(value: &str) -> String {
    value.replace('\\', "\\\\").replace('"', "\\\"")
}
