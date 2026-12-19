//! Video Compressor Desktop — clone ngetes.com/video-compressor (Rust + egui).
//!
//! Sama seperti tool web aslinya: kompresi H.264 (CRF 18-40, default 28),
//! batas resolusi (Asli/1080p/720p/480p) dan batas FPS (Asli/30/24),
//! progress + ETA + log, perbandingan ukuran sebelum/sesudah.
//! Bedanya: memakai ffmpeg native sistem (bukan ffmpeg.wasm) — jauh lebih
//! cepat dan tanpa batas ukuran file browser. Semua proses lokal.

use std::io::{BufRead, BufReader};
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{channel, Receiver, Sender};
use std::sync::Arc;
use std::time::{Duration, Instant};

use eframe::egui;

const APP_NAME: &str = "Video Compressor";
const VERSION: &str = "1.3.0";

// ---------------------------------------------------------------------------
// Helpers
// ---------------------------------------------------------------------------

fn fmt_size(bytes: u64) -> String {
    const UNITS: [&str; 5] = ["B", "KB", "MB", "GB", "TB"];
    let mut v = bytes as f64;
    let mut u = 0;
    while v >= 1024.0 && u < UNITS.len() - 1 {
        v /= 1024.0;
        u += 1;
    }
    if u == 0 {
        format!("{bytes} B")
    } else {
        format!("{v:.1} {}", UNITS[u])
    }
}

fn fmt_secs(s: f64) -> String {
    if !s.is_finite() || s < 0.0 {
        return "-".to_string();
    }
    let total = s as u64;
    let h = total / 3600;
    let m = (total % 3600) / 60;
    let sec = total % 60;
    if h > 0 {
        format!("{h}:{m:02}:{sec:02}")
    } else {
        format!("{m}:{sec:02}")
    }
}

fn fmt_clock(d: Duration) -> String {
    fmt_secs(d.as_secs_f64())
}

fn exe_dir() -> Option<PathBuf> {
    std::env::current_exe().ok().and_then(|p| p.parent().map(|d| d.to_path_buf()))
}

/// Cari binary (ffmpeg/ffprobe): dulu di folder yang sama dengan aplikasi,
/// lalu di PATH sistem.
fn find_tool(name: &str) -> Option<PathBuf> {
    #[cfg(windows)]
    let names: Vec<String> = vec![format!("{name}.exe")];
    #[cfg(not(windows))]
    let names: Vec<String> = vec![name.to_string()];
    if let Some(dir) = exe_dir() {
        for n in &names {
            let p = dir.join(n);
            if p.is_file() {
                return Some(p);
            }
        }
    }
    // PATH
    let path_var = std::env::var_os("PATH")?;
    for dir in std::env::split_paths(&path_var) {
        for n in &names {
            let p = dir.join(n);
            if p.is_file() {
                return Some(p);
            }
        }
    }
    None
}

fn ffmpeg_path() -> Option<PathBuf> {
    find_tool("ffmpeg")
}

fn ffprobe_path() -> Option<PathBuf> {
    find_tool("ffprobe")
}

/// Font untuk watermark (drawtext butuh fontfile). Cari di lokasi umum.
fn find_font() -> Option<PathBuf> {
    let candidates: &[&str] = &[
        "/usr/share/fonts/truetype/dejavu/DejaVuSans.ttf",
        "/usr/share/fonts/truetype/dejavu/DejaVuSans-Bold.ttf",
        "/usr/share/fonts/TTF/DejaVuSans.ttf",
        #[cfg(windows)]
        "C:\\Windows\\Fonts\\arial.ttf",
    ];
    for c in candidates {
        let p = PathBuf::from(c);
        if p.is_file() {
            return Some(p);
        }
    }
    None
}

fn escape_drawtext(s: &str) -> String {
    s.replace('\\', "\\\\")
        .replace('\'', "\\'")
        .replace(':', "\\:")
        .replace(',', "\\,")
        .replace('%', "\\%")
}
fn parse_fps(s: &str) -> f64 {
    if let Some((a, b)) = s.split_once('/') {
        let n: f64 = a.parse().unwrap_or(0.0);
        let d: f64 = b.parse().unwrap_or(1.0);
        if d != 0.0 {
            return n / d;
        }
        return 0.0;
    }
    s.parse().unwrap_or(0.0)
}

// ---------------------------------------------------------------------------
// ffprobe
// ---------------------------------------------------------------------------

#[derive(Clone, Debug, Default)]
struct VideoInfo {
    duration_secs: f64,
    width: u32,
    height: u32,
    fps: f64,
    has_audio: bool,
    size_bytes: u64,
    codec: String,
    bitrate_bps: u64, // bitrate total file (video+audio)
}

impl VideoInfo {
    fn total_bps(&self) -> f64 {
        if self.bitrate_bps > 0 {
            self.bitrate_bps as f64
        } else if self.duration_secs > 0.0 {
            self.size_bytes as f64 * 8.0 / self.duration_secs
        } else {
            0.0
        }
    }
    /// Bit per piksel sumber — kecil berarti file asli sudah sangat efisien.
    fn bits_per_pixel(&self) -> f64 {
        let px = self.width as f64 * self.height as f64 * self.fps.max(1.0);
        if px > 0.0 { self.total_bps() / px } else { 0.0 }
    }
    /// Perkiraan kasar bpp yang dibutuhkan H.264 pada CRF tertentu.
    fn crf_bpp_need(crf: u32) -> f64 {
        match crf {
            0..=18 => 0.30,
            19..=20 => 0.24,
            21..=22 => 0.18,
            23..=24 => 0.14,
            25..=26 => 0.11,
            27..=28 => 0.085,
            29..=30 => 0.065,
            31..=32 => 0.05,
            _ => 0.035,
        }
    }
    /// Risiko hasil LEBIH BESAR dari asli: sumber sudah efisien
    /// (mis. HEVC/AV1 bitrate rendah) tapi CRF menargetkan kualitas
    /// lebih tinggi daripada yang dimiliki sumber.
    fn risk_grow(&self, crf: u32) -> bool {
        let bpp = self.bits_per_pixel();
        bpp > 0.0 && bpp < Self::crf_bpp_need(crf) * 0.95
    }
}

/// "hemat 83,8%" atau "lebih besar 25,0%" — jangan sembunyikan tanda minus.
fn fmt_saved(in_size: u64, out_size: u64) -> String {
    if in_size == 0 {
        return "hemat 0%".to_string();
    }
    let pct = (in_size as f64 - out_size as f64) / in_size as f64 * 100.0;
    if pct >= 0.0 {
        format!("hemat {pct:.1}%")
    } else {
        format!("lebih besar {:.1}%", -pct)
    }
}

fn probe(path: &PathBuf) -> Option<VideoInfo> {
    let ffprobe = ffprobe_path()?;
    let out = Command::new(ffprobe)
        .args([
            "-v", "quiet",
            "-print_format", "json",
            "-show_format", "-show_streams",
        ])
        .arg(path)
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    let v: serde_json::Value = serde_json::from_slice(&out.stdout).ok()?;
    let mut info = VideoInfo {
        size_bytes: std::fs::metadata(path).map(|m| m.len()).unwrap_or(0),
        ..Default::default()
    };
    if let Some(d) = v
        .get("format")
        .and_then(|f| f.get("duration"))
        .and_then(|d| d.as_str())
        .and_then(|d| d.parse::<f64>().ok())
    {
        info.duration_secs = d;
    }
    info.bitrate_bps = v
        .get("format")
        .and_then(|f| f.get("bit_rate"))
        .and_then(|b| b.as_str())
        .and_then(|b| b.parse::<u64>().ok())
        .unwrap_or(0);
    for s in v.get("streams").and_then(|s| s.as_array()).into_iter().flatten() {
        let ctype = s.get("codec_type").and_then(|c| c.as_str()).unwrap_or("");
        if ctype == "video" && info.width == 0 {
            info.codec = s.get("codec_name").and_then(|c| c.as_str()).unwrap_or("").to_string();
            info.width = s.get("width").and_then(|w| w.as_u64()).unwrap_or(0) as u32;
            info.height = s.get("height").and_then(|h| h.as_u64()).unwrap_or(0) as u32;
            let fps_s = s
                .get("avg_frame_rate")
                .and_then(|f| f.as_str())
                .unwrap_or("0/1");
            info.fps = parse_fps(fps_s);
            if info.duration_secs == 0.0 {
                if let Some(d) = s
                    .get("duration")
                    .and_then(|d| d.as_str())
                    .and_then(|d| d.parse::<f64>().ok())
                {
                    info.duration_secs = d;
                }
            }
        } else if ctype == "audio" {
            info.has_audio = true;
        }
    }
    Some(info)
}

fn ffmpeg_version() -> Option<String> {
    let ffmpeg = ffmpeg_path()?;
    let out = Command::new(ffmpeg)
        .args(["-version"])
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    let text = String::from_utf8_lossy(&out.stdout);
    text.lines().next().map(|l| l.trim().to_string())
}

// ---------------------------------------------------------------------------
// Job (ffmpeg di thread)
// ---------------------------------------------------------------------------

enum Msg {
    Progress(f64), // 0.0..=1.0
    Log(String),
    Finished { success: bool, out_size: u64, elapsed: Duration },
}

struct JobSpec {
    input: PathBuf,
    output: PathBuf,
    crf: u32,
    preset: String, // veryfast (seperti web) | medium | slow
    cap_size: bool, // batasi bitrate agar hasil tidak lebih besar dari asli
    max_height: u32, // 0 = asli
    max_fps: u32,    // 0 = asli
    watermark: Option<String>, // None = mati (default; di web selalu nyala)
    info: VideoInfo,
    sample_secs: f64, // 0 = encode penuh; >0 = uji potongan tengah sepanjang ini
}

fn output_path(input: &PathBuf) -> PathBuf {
    output_path_suffix(input, "compressed")
}

fn sample_output_path(input: &PathBuf) -> PathBuf {
    output_path_suffix(input, "sample30")
}

fn output_path_suffix(input: &PathBuf, suffix: &str) -> PathBuf {
    let stem = input
        .file_stem()
        .map(|s| s.to_string_lossy().to_string())
        .unwrap_or_else(|| "video".to_string());
    let dir = input
        .parent()
        .map(|p| p.to_path_buf())
        .unwrap_or_else(|| PathBuf::from("."));
    let mut n = 0;
    loop {
        let name = if n == 0 {
            format!("{stem}-{suffix}.mp4")
        } else {
            format!("{stem}-{suffix}-{n}.mp4")
        };
        let p = dir.join(name);
        if !p.exists() {
            return p;
        }
        n += 1;
    }
}

/// Panjang potongan uji yang benar-benar di-encode (tidak melebihi durasi).
fn actual_sample_secs(info: &VideoInfo, sample_secs: f64) -> f64 {
    if sample_secs > 0.0 && info.duration_secs > 0.0 {
        sample_secs.min(info.duration_secs)
    } else {
        0.0
    }
}

fn run_job(spec: JobSpec, tx: Sender<Msg>, cancel: Arc<AtomicBool>) {
    let start = Instant::now();
    let mut vf: Vec<String> = Vec::new();
    if spec.max_height > 0 && spec.info.height > spec.max_height {
        vf.push(format!("scale=-2:{}", spec.max_height));
    }
    if spec.max_fps > 0 && spec.info.fps > spec.max_fps as f64 {
        vf.push(format!("fps={}", spec.max_fps));
    }
    if let Some(text) = &spec.watermark {
        match find_font() {
            Some(font) => {
                vf.push(format!(
                    "drawtext=fontfile={}:text='{}':fontsize=24:fontcolor=white@0.8:box=1:boxcolor=black@0.4:boxborderw=6:x=(w-text_w-16):y=(h-text_h-16)",
                    font.display(),
                    escape_drawtext(text)
                ));
            }
            None => {
                let _ = tx.send(Msg::Log("Watermark diminta tapi tidak ada font yang ditemukan — lanjut tanpa watermark.".to_string()));
            }
        }
    }

    let Some(ffmpeg) = ffmpeg_path() else {
        let _ = tx.send(Msg::Log("ffmpeg tidak ditemukan.".to_string()));
        let _ = tx.send(Msg::Finished { success: false, out_size: 0, elapsed: start.elapsed() });
        return;
    };
    // Batas ukuran: CRF adalah target KUALITAS, bukan target ukuran.
    // Bila sumber sudah efisien (HEVC/AV1 bitrate rendah), CRF rendah
    // bisa menghasilkan file LEBIH BESAR dari aslinya.
    //
    // v1.2 memakai -maxrate ±90% bitrate sumber dengan -bufsize 2x.
    // Itu cukup untuk file panjang, tapi pada klip PENDEK burst VBV
    // di awal (terukur ±setengah bufsize) belum sempat teramortisasi:
    // klip HEVC 6 detik dengan batas aktif tetap jadi lebih besar 4,5%.
    // v1.2.1: bufsize diperkecil jadi 1x maxrate, dan untuk klip
    // pendek maxrate diturunkan lagi mengikuti durasi, dengan target
    // total hasil <=94% file asli setelah burst diperhitungkan.
    // File panjang tetap ±90% seperti v1.2.
    let cap_kbps: Option<u64> = if spec.cap_size && spec.info.total_bps() > 0.0 {
        let audio_kbps: f64 = if spec.info.has_audio { 96.0 } else { 0.0 };
        let total_kbps = spec.info.total_bps() / 1000.0;
        let cap90 = 0.90 * total_kbps - audio_kbps;
        let dur = spec.info.duration_secs;
        let cap = if dur > 0.0 {
            let short_cap = (0.94 * total_kbps * dur - audio_kbps * dur) / (dur + 0.5);
            cap90.min(short_cap)
        } else {
            cap90
        };
        Some((cap.max(100.0)) as u64)
    } else {
        None
    };
    if let Some(k) = cap_kbps {
        let _ = tx.send(Msg::Log(format!(
            "Batas ukuran aktif: bitrate video maks {k} kbps agar hasil tidak lebih besar dari file asli (±90%; klip pendek dibatasi lebih ketat)."
        )));
    }
    // Uji potongan: ambil dari TENGAH file (awal sering berupa intro/logo
    // yang tidak mewakili isi), dengan pengaturan persis seperti encode penuh
    // termasuk batas ukurannya, supaya perkiraannya jujur.
    let sample = actual_sample_secs(&spec.info, spec.sample_secs);
    let sample_start = if sample > 0.0 {
        ((spec.info.duration_secs - sample) / 2.0).max(0.0)
    } else {
        0.0
    };
    if sample > 0.0 {
        let _ = tx.send(Msg::Log(format!(
            "Mode uji: encode {:.0} detik dari tengah file (mulai {}) dengan pengaturan yang sama seperti encode penuh.",
            sample,
            fmt_secs(sample_start)
        )));
    }
    let mut cmd = Command::new(ffmpeg);
    cmd.arg("-y");
    if sample > 0.0 {
        cmd.args(["-ss", &format!("{sample_start:.3}")]);
    }
    cmd.arg("-i")
        .arg(&spec.input)
        .args(["-c:v", "libx264", "-preset", &spec.preset])
        .args(["-crf", &spec.crf.to_string()]);
    if let Some(k) = cap_kbps {
        cmd.args(["-maxrate", &format!("{k}k"), "-bufsize", &format!("{k}k")]);
    }
    if !vf.is_empty() {
        cmd.args(["-vf", &vf.join(",")]);
    }
    if spec.info.has_audio {
        cmd.args(["-c:a", "aac", "-b:a", "96k"]);
    } else {
        cmd.args(["-an"]);
    }
    if sample > 0.0 {
        cmd.args(["-t", &format!("{sample:.3}")]);
    }
    cmd.args(["-movflags", "+faststart"])
        .args(["-progress", "pipe:1", "-nostats"])
        .arg(&spec.output)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let _ = tx.send(Msg::Log(format!(
        "ffmpeg -i \"{}\" -c:v libx264 -preset {} -crf {}{}{} -movflags +faststart \"{}\"",
        spec.input.display(),
        spec.preset,
        spec.crf,
        if vf.is_empty() { String::new() } else { format!(" -vf {}", vf.join(",")) },
        if spec.info.has_audio { " -c:a aac -b:a 96k".to_string() } else { " -an".to_string() },
        spec.output.display(),
    )));

    let mut child: Child = match cmd.spawn() {
        Ok(c) => c,
        Err(e) => {
            let _ = tx.send(Msg::Log(format!("Gagal menjalankan ffmpeg: {e}")));
            let _ = tx.send(Msg::Finished { success: false, out_size: 0, elapsed: start.elapsed() });
            return;
        }
    };

    // Pembaca progress (stdout) — baris "out_time_ms=...".
    // CATATAN: di output -progress ffmpeg, out_time_ms isinya MIKROdetik
    // (quirk lama ffmpeg: nilainya sama dengan out_time_us), jadi pembagi
    // harus durasi dalam mikrodetik, bukan milidetik.
    let tx_p = tx.clone();
    let job_secs = if sample > 0.0 { sample } else { spec.info.duration_secs };
    let duration_us = (job_secs * 1_000_000.0).max(1.0);
    if let Some(stdout) = child.stdout.take() {
        std::thread::spawn(move || {
            let reader = BufReader::new(stdout);
            for line in reader.lines().map_while(Result::ok) {
                let rest = line
                    .strip_prefix("out_time_ms=")
                    .or_else(|| line.strip_prefix("out_time_us="));
                if let Some(rest) = rest {
                    if let Ok(us) = rest.trim().parse::<f64>() {
                        let frac = (us / duration_us).clamp(0.0, 1.0);
                        let _ = tx_p.send(Msg::Progress(frac));
                    }
                }
            }
        });
    }
    // Pembaca log (stderr).
    let tx_e = tx.clone();
    if let Some(stderr) = child.stderr.take() {
        std::thread::spawn(move || {
            let reader = BufReader::new(stderr);
            for line in reader.lines().map_while(Result::ok) {
                // ffmpeg menulis banyak baris info; simpan yang berarti saja.
                let t = line.trim().to_string();
                if t.is_empty() || t.starts_with("frame=") {
                    continue;
                }
                let _ = tx_e.send(Msg::Log(t));
            }
        });
    }

    let mut success = false;
    loop {
        match child.try_wait() {
            Ok(Some(status)) => {
                success = status.success();
                break;
            }
            Ok(None) => {
                if cancel.load(Ordering::Relaxed) {
                    let _ = child.kill();
                    let _ = child.wait();
                    let _ = tx.send(Msg::Log("Dibatalkan pengguna.".to_string()));
                    break;
                }
                std::thread::sleep(Duration::from_millis(80));
            }
            Err(e) => {
                let _ = tx.send(Msg::Log(format!("Gagal menunggu ffmpeg: {e}")));
                break;
            }
        }
    }
    if !success {
        // Hapus file hasil setengah jadi (batal / gagal) agar tidak menyesatkan.
        if std::fs::remove_file(&spec.output).is_ok() {
            let _ = tx.send(Msg::Log("File hasil setengah jadi dihapus.".to_string()));
        }
    }
    let out_size = std::fs::metadata(&spec.output).map(|m| m.len()).unwrap_or(0);
    let _ = tx.send(Msg::Finished { success, out_size, elapsed: start.elapsed() });
}

// ---------------------------------------------------------------------------
// App
// ---------------------------------------------------------------------------

struct App {
    ffmpeg: Option<String>,
    input: Option<PathBuf>,
    info: Option<VideoInfo>,
    crf: u32,
    preset_idx: usize, // 0=Cepat veryfast, 1=Seimbang medium, 2=Tajam slow
    cap_size: bool,    // default nyala: hasil tidak boleh lebih besar dari asli
    max_height: u32, // 0 = asli
    max_fps: u32,    // 0 = asli
    watermark: bool, // default mati (di web selalu nyala)
    watermark_text: String,
    running: bool,
    progress: f64,
    speed: f64, // × kecepatan vs durasi video
    eta: Option<Duration>,
    job_start: Option<Instant>,
    cancel: Option<Arc<AtomicBool>>,
    rx: Option<Receiver<Msg>>,
    log: Vec<String>,
    result: Option<(PathBuf, u64, Duration)>, // output, size, elapsed
    result_is_sample: bool,
    running_sample: bool,
    error: Option<String>,
}

impl Default for App {
    fn default() -> Self {
        Self {
            ffmpeg: ffmpeg_version(),
            input: None,
            info: None,
            crf: 28,
            preset_idx: 1,
            cap_size: true,
            max_height: 0,
            max_fps: 0,
            watermark: false,
            watermark_text: "ngetes.com / video-compressor".to_string(),
            running: false,
            progress: 0.0,
            speed: 0.0,
            eta: None,
            job_start: None,
            cancel: None,
            rx: None,
            log: vec!["Siap. Pilih atau seret video ke sini.".to_string()],
            result: None,
            result_is_sample: false,
            running_sample: false,
            error: None,
        }
    }
}

impl App {
    fn with_input(path: PathBuf) -> Self {
        let mut app = Self::default();
        app.set_input(path);
        app
    }

    fn select_file(&mut self) {
        if let Some(p) = rfd::FileDialog::new()
            .add_filter("Video", &["mp4", "mov", "mkv", "webm", "avi", "m4v", "mpg", "mpeg", "3gp", "flv", "wmv"])
            .pick_file()
        {
            self.set_input(p);
        }
    }

    fn set_input(&mut self, p: PathBuf) {
        self.input = Some(p.clone());
        self.info = probe(&p);
        self.result = None;
        self.result_is_sample = false;
        self.error = None;
        self.progress = 0.0;
        self.eta = None;
        if let Some(info) = &self.info {
            self.log.push(format!(
                "Dipilih: {} — {} · {} · {}x{} @ {:.0} fps · {} · {:.1} Mbps",
                p.file_name().map(|n| n.to_string_lossy().to_string()).unwrap_or_default(),
                fmt_size(info.size_bytes),
                fmt_secs(info.duration_secs),
                info.width,
                info.height,
                info.fps,
                if info.codec.is_empty() { "?".to_string() } else { info.codec.to_uppercase() },
                info.total_bps() / 1_000_000.0,
            ));
        } else {
            self.error = Some("Tidak bisa membaca info video (ffprobe gagal). Pastikan file-nya video yang valid.".to_string());
        }
    }

    fn start(&mut self, sample: bool) {
        let Some(input) = self.input.clone() else { return };
        let Some(info) = self.info.clone() else { return };
        if self.ffmpeg.is_none() {
            self.error = Some("ffmpeg tidak ditemukan di sistem. Instal ffmpeg dulu (mis. sudo apt install ffmpeg), lalu buka lagi aplikasi ini.".to_string());
            return;
        }
        let output = if sample { sample_output_path(&input) } else { output_path(&input) };
        let watermark = if self.watermark && !self.watermark_text.trim().is_empty() {
            Some(self.watermark_text.trim().to_string())
        } else {
            None
        };
        let preset = ["veryfast", "medium", "slow"][self.preset_idx.min(2)].to_string();
        let spec = JobSpec { input, output: output.clone(), crf: self.crf, preset, cap_size: self.cap_size, max_height: self.max_height, max_fps: self.max_fps, watermark, info, sample_secs: if sample { 30.0 } else { 0.0 } };
        let (tx, rx) = channel::<Msg>();
        let cancel = Arc::new(AtomicBool::new(false));
        let cancel2 = cancel.clone();
        self.rx = Some(rx);
        self.cancel = Some(cancel);
        self.running = true;
        self.progress = 0.0;
        self.speed = 0.0;
        self.eta = None;
        self.result = None;
        self.result_is_sample = sample;
        self.running_sample = sample;
        self.error = None;
        self.job_start = Some(Instant::now());
        self.log.push(format!("{} → {}", if sample { "Mulai uji 30 detik" } else { "Mulai kompresi" }, output.display()));
        std::thread::spawn(move || run_job(spec, tx, cancel2));
    }

    fn poll(&mut self) {
        let mut done: Option<(bool, u64, Duration)> = None;
        if let Some(rx) = &self.rx {
            while let Ok(msg) = rx.try_recv() {
                match msg {
                    Msg::Progress(f) => {
                        self.progress = f;
                        if let Some(t0) = self.job_start {
                            let el = t0.elapsed();
                            if f > 0.02 {
                                let total = el.as_secs_f64() / f;
                                self.eta = Some(Duration::from_secs_f64((total - el.as_secs_f64()).max(0.0)));
                            }
                            if let Some(info) = &self.info {
                                if el.as_secs_f64() > 0.0 {
                                    let job_secs = if self.running_sample { actual_sample_secs(info, 30.0) } else { info.duration_secs };
                                    self.speed = (f * job_secs) / el.as_secs_f64();
                                }
                            }
                        }
                    }
                    Msg::Log(line) => {
                        self.log.push(line);
                        if self.log.len() > 300 {
                            self.log.drain(..self.log.len() - 300);
                        }
                    }
                    Msg::Finished { success, out_size, elapsed } => {
                        done = Some((success, out_size, elapsed));
                    }
                }
            }
        }
        if let Some((success, out_size, elapsed)) = done {
            self.running = false;
            self.rx = None;
            self.cancel = None;
            self.job_start = None;
            self.eta = None;
            if success {
                // Nama output disimpan di log saat job dimulai ("Mulai kompresi → ...").
                let out_path = self
                    .log
                    .iter()
                    .rev()
                    .find_map(|l| l.strip_prefix("Mulai kompresi → ").or_else(|| l.strip_prefix("Mulai uji 30 detik → ")).map(|s| PathBuf::from(s.trim())))
                    .unwrap_or_else(|| output_path(self.input.as_ref().unwrap()));
                self.progress = 1.0;
                self.result = Some((out_path.clone(), out_size, elapsed));
                if let Some(info) = &self.info {
                    if self.result_is_sample {
                        let sample = actual_sample_secs(info, 30.0);
                        if sample > 0.0 && info.duration_secs > sample {
                            let ratio = info.duration_secs / sample;
                            let est_size = (out_size as f64 * ratio) as u64;
                            let est_time = Duration::from_secs_f64(elapsed.as_secs_f64() * ratio);
                            self.log.push(format!(
                                "Uji {:.0} detik selesai dalam {} — perkiraan encode penuh: {} → ±{} ({}), waktu ±{}. Perkiraan dari potongan tengah, hasil akhir bisa berbeda.",
                                sample,
                                fmt_clock(elapsed),
                                fmt_size(info.size_bytes),
                                fmt_size(est_size),
                                fmt_saved(info.size_bytes, est_size),
                                fmt_clock(est_time)
                            ));
                        } else {
                            self.log.push(format!(
                                "Uji selesai dalam {} — {} → {} ({})",
                                fmt_clock(elapsed),
                                fmt_size(info.size_bytes),
                                fmt_size(out_size),
                                fmt_saved(info.size_bytes, out_size)
                            ));
                        }
                    } else {
                        self.log.push(format!(
                            "Selesai dalam {} — {} → {} ({})",
                            fmt_clock(elapsed),
                            fmt_size(info.size_bytes),
                            fmt_size(out_size),
                            fmt_saved(info.size_bytes, out_size)
                        ));
                    }
                }
            } else {
                self.error = Some("Kompresi gagal — lihat log untuk detail ffmpeg.".to_string());
            }
        }
    }
}

impl eframe::App for App {
    fn update(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        // Seret & letak file ke jendela.
        for f in ctx.input(|i| i.raw.dropped_files.clone()) {
            if let Some(p) = f.path {
                self.set_input(p);
            }
        }
        self.poll();
        if self.running {
            ctx.request_repaint_after(Duration::from_millis(120));
        }

        egui::CentralPanel::default().show(ctx, |ui| {
            ui.heading("🎬 Video Compressor");
            ui.label("Kecilkan ukuran video (H.264 CRF) — clone ngetes.com/video-compressor, versi desktop.");
            ui.label("Memakai ffmpeg sistem (bukan ffmpeg.wasm): lebih cepat, tanpa batas ukuran file. File tidak pernah dikirim ke server.");
            ui.separator();

            // Status ffmpeg.
            match &self.ffmpeg {
                Some(v) => {
                    ui.label(format!("ffmpeg ditemukan: {v}"));
                }
                None => {
                    ui.colored_label(egui::Color32::RED, "⚠ ffmpeg tidak ditemukan di sistem — instal ffmpeg agar bisa mengompres.");
                }
            }
            ui.add_space(6.0);

            // Zona pilih file.
            let file_label = match (&self.input, &self.info) {
                (Some(p), Some(info)) => format!(
                    "📹 {}\n{} · {} · {}x{} @ {:.0} fps · {} · {:.1} Mbps",
                    p.file_name().map(|n| n.to_string_lossy().to_string()).unwrap_or_default(),
                    fmt_size(info.size_bytes),
                    fmt_secs(info.duration_secs),
                    info.width,
                    info.height,
                    info.fps,
                    if info.codec.is_empty() { "?".to_string() } else { info.codec.to_uppercase() },
                    info.total_bps() / 1_000_000.0,
                ),
                (Some(p), None) => format!("📹 {}", p.display()),
                _ => "🎬 Klik atau seret video ke sini".to_string(),
            };
            if ui
                .add_sized([ui.available_width(), 64.0], egui::Button::new(file_label))
                .clicked()
            {
                self.select_file();
            }
            ui.add_space(8.0);

            // CRF.
            ui.label(format!("Kompresi (CRF): {}", self.crf));
            ui.label("Kecil = kualitas tinggi tapi file besar · Besar = file kecil");
            ui.add(egui::Slider::new(&mut self.crf, 18..=40).text("CRF"));
            ui.label("CRF 28 = hemat besar, detail bisa pecah · setajam aslinya: CRF 20–23");
            ui.add_space(4.0);

            // Preset encode x264 (web selalu veryfast; desktop bisa lebih tajam).
            ui.label("Preset encode");
            ui.label("Makin lambat preset, makin tajam & efisien hasilnya di CRF yang sama");
            ui.horizontal(|ui| {
                for (i, label) in ["Cepat (seperti web)", "Seimbang", "Tajam (lambat)"].iter().enumerate() {
                    ui.radio_value(&mut self.preset_idx, i, *label);
                }
            });
            ui.add_space(4.0);

            // Batas ukuran + peringatan hasil bisa membesar.
            ui.checkbox(&mut self.cap_size, "Batasi agar hasil tidak lebih besar dari file asli");
            if let Some(info) = &self.info {
                if info.risk_grow(self.crf) {
                    if self.cap_size {
                        ui.colored_label(
                            egui::Color32::from_rgb(220, 160, 40),
                            format!(
                                "⚠ File asli sudah efisien ({} {:.1} Mbps) — CRF {} tanpa batas bisa membuat hasil LEBIH BESAR. Batas ukuran aktif: hasil dibatasi agar tidak lebih besar dari file asli (±90%, klip pendek lebih ketat), kualitas mengikuti batas itu. Untuk hemat lebih besar, naikkan CRF ke 28+.",
                                if info.codec.is_empty() { "?".to_string() } else { info.codec.to_uppercase() },
                                info.total_bps() / 1_000_000.0,
                                self.crf
                            ),
                        );
                    } else {
                        ui.colored_label(
                            egui::Color32::RED,
                            format!(
                                "⚠ File asli sudah efisien ({} {:.1} Mbps) — CRF {} kemungkinan membuat hasil LEBIH BESAR dari aslinya. Aktifkan batas ukuran di atas atau naikkan CRF ke 28+.",
                                if info.codec.is_empty() { "?".to_string() } else { info.codec.to_uppercase() },
                                info.total_bps() / 1_000_000.0,
                                self.crf
                            ),
                        );
                    }
                }
            }
            ui.add_space(4.0);

            // Resolusi.
            ui.label("Resolusi output");
            ui.label("Video Retina 2K+ jauh lebih cepat kalau dibatasi 1080p");
            ui.horizontal(|ui| {
                for (v, label) in [(0u32, "Asli"), (1080, "1080p"), (720, "720p"), (480, "480p")] {
                    ui.radio_value(&mut self.max_height, v, label);
                }
            });
            ui.add_space(4.0);

            // Watermark (di web selalu nyala; di desktop opsional, default mati).
            ui.checkbox(&mut self.watermark, "Watermark di pojok kanan bawah");
            if self.watermark {
                ui.horizontal(|ui| {
                    ui.label("Teks:");
                    ui.text_edit_singleline(&mut self.watermark_text);
                });
            }
            ui.add_space(8.0);
            ui.label("Frame rate");
            ui.label("Screen recording biasanya cukup 30 fps");
            ui.horizontal(|ui| {
                for (v, label) in [(0u32, "Asli"), (30, "30 fps"), (24, "24 fps")] {
                    ui.radio_value(&mut self.max_fps, v, label);
                }
            });
            ui.add_space(8.0);

            if let Some(input) = &self.input {
                ui.label(format!("Hasil akan disimpan sebagai: {}", output_path(input).display()));
            }

            if let Some(e) = &self.error {
                ui.colored_label(egui::Color32::RED, e);
            }

            // Tombol aksi.
            ui.horizontal(|ui| {
                let can_start = self.input.is_some() && self.info.is_some() && !self.running;
                if ui
                    .add_enabled(can_start, egui::Button::new("▶  Kompres"))
                    .clicked()
                {
                    self.start(false);
                }
                if ui
                    .add_enabled(can_start, egui::Button::new("Uji 30 detik dulu"))
                    .clicked()
                {
                    self.start(true);
                }
                if self.running {
                    if ui.button("✕  Batalkan").clicked() {
                        if let Some(c) = &self.cancel {
                            c.store(true, Ordering::Relaxed);
                        }
                    }
                }
                if let Some((out, _, _)) = &self.result {
                    if ui.button("📂 Buka file hasil").clicked() {
                        let _ = open::that(out);
                    }
                    if ui.button("📁 Buka folder").clicked() {
                        if let Some(parent) = out.parent() {
                            let _ = open::that(parent);
                        }
                    }
                }
            });
            ui.add_space(6.0);

            // Progress + hasil.
            if self.running || self.progress > 0.0 {
                ui.add(egui::ProgressBar::new(self.progress as f32).show_percentage());
                let mut status = format!("{:.0}%", self.progress * 100.0);
                if self.speed > 0.0 {
                    status.push_str(&format!(" · {:.1}×", self.speed));
                }
                if let Some(t0) = self.job_start {
                    status.push_str(&format!(" · berjalan {}", fmt_clock(t0.elapsed())));
                }
                if let Some(eta) = self.eta {
                    status.push_str(&format!(" · sisa ±{}", fmt_clock(eta)));
                }
                ui.label(status);
            }
            if let (Some((out, out_size, elapsed)), Some(info)) =
                (&self.result, &self.info)
            {
                ui.separator();
                if self.result_is_sample {
                    let sample = actual_sample_secs(info, 30.0);
                    ui.heading("Hasil uji 30 detik");
                    ui.label(format!("Sebelum: {}", fmt_size(info.size_bytes)));
                    if sample > 0.0 && info.duration_secs > sample {
                        let ratio = info.duration_secs / sample;
                        let est_size = (*out_size as f64 * ratio) as u64;
                        let est_time = Duration::from_secs_f64(elapsed.as_secs_f64() * ratio);
                        ui.label(format!(
                            "Perkiraan hasil penuh: ±{}  ({})",
                            fmt_size(est_size),
                            fmt_saved(info.size_bytes, est_size)
                        ));
                        ui.label(format!(
                            "Perkiraan waktu encode penuh: ±{} (uji ini {} · potongan tengah, hasil akhir bisa berbeda)",
                            fmt_clock(est_time),
                            fmt_clock(*elapsed)
                        ));
                    } else {
                        ui.label(format!("Sesudah: {}  ({})", fmt_size(*out_size), fmt_saved(info.size_bytes, *out_size)));
                    }
                    ui.label(format!("File uji: {}", out.display()));
                } else {
                    let saved_txt = fmt_saved(info.size_bytes, *out_size);
                    ui.heading("Selesai");
                    ui.label(format!("Sebelum: {}", fmt_size(info.size_bytes)));
                    ui.label(format!("Sesudah: {}  ({})", fmt_size(*out_size), saved_txt));
                    ui.label(format!("Waktu: {} · File: {}", fmt_clock(*elapsed), out.display()));
                }
            }

            // Log.
            ui.separator();
            ui.label("Log");
            egui::ScrollArea::vertical()
                .max_height(160.0)
                .stick_to_bottom(true)
                .show(ui, |ui| {
                    for line in &self.log {
                        ui.monospace(line);
                    }
                });
        });
    }
}

/// Mode CLI (untuk skrip / pengujian), sesuai README:
///   --check | --probe <file> | --compress <file> [--crf N] [--res N] [--fps N] [-o out] [--watermark "teks"]
/// Mengembalikan true bila CLI menangani argumen (program selesai di sini).
fn cli_mode(args: &[String]) -> Option<i32> {
    if args.iter().any(|a| a == "--check") {
        match (ffmpeg_path(), ffprobe_path()) {
            (Some(f), Some(p)) => {
                println!("ffmpeg:  {}", f.display());
                println!("ffprobe: {}", p.display());
                if let Some(v) = ffmpeg_version() {
                    println!("{v}");
                }
                Some(0)
            }
            _ => {
                eprintln!("ffmpeg/ffprobe tidak ditemukan (cari di folder aplikasi lalu PATH).");
                Some(1)
            }
        }
    } else if let Some(i) = args.iter().position(|a| a == "--probe") {
        let Some(file) = args.get(i + 1) else {
            eprintln!("Pakai: --probe <file video>");
            return Some(2);
        };
        match probe(&PathBuf::from(file)) {
            Some(info) => {
                println!("durasi: {} ({} dtk)", fmt_secs(info.duration_secs), info.duration_secs);
                println!("resolusi: {}x{}", info.width, info.height);
                println!("fps: {:.2}", info.fps);
                println!("audio: {}", if info.has_audio { "ada" } else { "tidak ada" });
                println!("ukuran: {} ({} byte)", fmt_size(info.size_bytes), info.size_bytes);
                println!("codec: {}", if info.codec.is_empty() { "?".to_string() } else { info.codec.to_uppercase() });
                println!("bitrate: {:.1} Mbps", info.total_bps() / 1_000_000.0);
                Some(0)
            }
            None => {
                eprintln!("Tidak bisa membaca info video: {file}");
                Some(1)
            }
        }
    } else if let Some(i) = args.iter().position(|a| a == "--compress") {
        let Some(file) = args.get(i + 1).cloned() else {
            eprintln!("Pakai: --compress <file video> [--crf N] [--preset cepat|seimbang|tajam] [--res N] [--fps N] [-o out] [--watermark \"teks\"] [--no-cap] [--sample 30]");
            return Some(2);
        };
        let input = PathBuf::from(&file);
        let mut crf = 28u32;
        let mut preset = "medium".to_string();
        let mut res = 0u32;
        let mut fps = 0u32;
        let mut out: Option<PathBuf> = None;
        let mut watermark: Option<String> = None;
        let mut cap_size = true;
        let mut sample_secs = 0.0f64;
        let mut j = i + 2;
        while j < args.len() {
            if args[j] == "--no-cap" {
                cap_size = false;
                j += 1;
                continue;
            }
            match args[j].as_str() {
                "--crf" => crf = args.get(j + 1).and_then(|v| v.parse().ok()).unwrap_or(28),
                "--preset" => {
                    preset = match args.get(j + 1).map(|s| s.to_lowercase()).as_deref() {
                        Some("cepat") | Some("veryfast") => "veryfast",
                        Some("tajam") | Some("slow") => "slow",
                        _ => "medium",
                    }
                    .to_string()
                }
                "--res" => res = args.get(j + 1).and_then(|v| v.parse().ok()).unwrap_or(0),
                "--fps" => fps = args.get(j + 1).and_then(|v| v.parse().ok()).unwrap_or(0),
                "-o" => out = args.get(j + 1).map(PathBuf::from),
                "--watermark" => watermark = args.get(j + 1).cloned(),
                "--sample" => sample_secs = args.get(j + 1).and_then(|v| v.parse().ok()).unwrap_or(30.0),
                _ => {}
            }
            j += 2;
        }
        let Some(info) = probe(&input) else {
            eprintln!("Tidak bisa membaca info video: {file}");
            return Some(1);
        };
        let output = out.unwrap_or_else(|| if sample_secs > 0.0 { sample_output_path(&input) } else { output_path(&input) });
        let spec = JobSpec { input: input.clone(), output: output.clone(), crf, preset, cap_size, max_height: res, max_fps: fps, watermark, info: info.clone(), sample_secs };
        let (tx, rx) = channel::<Msg>();
        let cancel = Arc::new(AtomicBool::new(false));
        std::thread::spawn(move || run_job(spec, tx, cancel));
        let mut last_pct = -1i64;
        let mut result: Option<(bool, u64, Duration)> = None;
        for msg in rx.iter() {
            match msg {
                Msg::Progress(f) => {
                    let pct = (f * 100.0) as i64;
                    if pct != last_pct {
                        println!("{pct}%");
                        last_pct = pct;
                    }
                }
                Msg::Log(l) => eprintln!("{l}"),
                Msg::Finished { success, out_size, elapsed } => {
                    result = Some((success, out_size, elapsed));
                    break;
                }
            }
        }
        match result {
            Some((true, out_size, elapsed)) => {
                let sample = actual_sample_secs(&info, sample_secs);
                if sample > 0.0 && info.duration_secs > sample {
                    let ratio = info.duration_secs / sample;
                    let est_size = (out_size as f64 * ratio) as u64;
                    let est_time = Duration::from_secs_f64(elapsed.as_secs_f64() * ratio);
                    println!("Uji {:.0} detik selesai dalam {} — perkiraan encode penuh: {} → ±{} ({}), waktu ±{}. Perkiraan dari potongan tengah, hasil akhir bisa berbeda.",
                        sample,
                        fmt_clock(elapsed),
                        fmt_size(info.size_bytes),
                        fmt_size(est_size),
                        fmt_saved(info.size_bytes, est_size),
                        fmt_clock(est_time));
                } else {
                    println!("Selesai dalam {} — {} → {} ({})",
                        fmt_clock(elapsed),
                        fmt_size(info.size_bytes),
                        fmt_size(out_size),
                        fmt_saved(info.size_bytes, out_size));
                }
                println!("File: {}", output.display());
                Some(0)
            }
            _ => {
                eprintln!("Kompresi gagal.");
                Some(1)
            }
        }
    } else {
        None
    }
}

fn main() -> eframe::Result<()> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    if let Some(code) = cli_mode(&args) {
        std::process::exit(code);
    }
    // "Open With": argumen pertama berupa file video langsung dimuat.
    let open_file = args.iter().find(|a| !a.starts_with("--")).and_then(|a| {
        let p = PathBuf::from(a);
        if p.is_file() { Some(p) } else { None }
    });
    let options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_inner_size([620.0, 760.0])
            .with_min_inner_size([520.0, 560.0]),
        ..Default::default()
    };
    eframe::run_native(
        &format!("{APP_NAME} {VERSION}"),
        options,
        Box::new(move |_cc| {
            Ok(Box::new(match open_file {
                Some(p) => App::with_input(p),
                None => App::default(),
            }))
        }),
    )
}
