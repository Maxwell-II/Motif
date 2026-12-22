//! 本地轻量语音输入模块：纯 Rust `cpal` 录音 + 预编译 `sherpa-onnx-offline` CLI + SenseVoice-Small int8。
//!
//! 设计红线：
//! - 零 C/C++ 编译依赖，保持 Cargo.toml 纯 Rust（兼容 macOS Universal CI）。
//! - 模型与二进制目录存本机 `app_config_dir()/config.json`（键名 `voice_dir`），绝不写进同步数据目录。
//! - Windows 当 `D:\tool` 存在时默认落盘 `D:\tool\motif-voice`（避免占用 C 盘空间），临时文件也在 `voice_dir` 下。

use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};
use cpal::SampleFormat;
use serde::Serialize;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use tauri::{AppHandle, Emitter, Manager};

#[cfg(target_os = "windows")]
use std::os::windows::process::CommandExt;

#[cfg(target_os = "windows")]
const CREATE_NO_WINDOW: u32 = 0x0800_0000;

/// 录音目标采样率（SenseVoice / Whisper 通用 16kHz）
pub const TARGET_SAMPLE_RATE: u32 = 16_000;
/// 最长单次录音保护上限（秒），避免忘关录音耗尽内存
const MAX_RECORDING_SECONDS: usize = 300;
/// 过短误触阈值（秒），低于此值直接视为空结果
const MIN_RECORDING_SECONDS: f32 = 0.15;

// 预编译二进制与模型官方 Release 地址（已在实机验证连通性）
const SHERPA_VERSION: &str = "v2.0.4";
// 使用 FunAudioLLM 官方原版 SenseVoice-Small int8（2024-07-17）：实测中英标点与 ITN 明显优于粤语微调版 2025-09-09
const MODEL_URL: &str = "https://github.com/k2-fsa/sherpa-onnx/releases/download/asr-models/sherpa-onnx-sense-voice-zh-en-ja-ko-yue-int8-2024-07-17.tar.bz2";
const MODEL_ESTIMATED_BYTES: u64 = 163_000_000; // ~155.5 MB

#[cfg(all(target_os = "windows", target_arch = "x86_64"))]
const BIN_URL: &str = "https://github.com/k2-fsa/sherpa-onnx/releases/download/v2.0.4/sherpa-onnx-v2.0.4-win-x64-shared-MT-Release-no-tts.tar.bz2";
#[cfg(all(target_os = "windows", target_arch = "x86_64"))]
const BIN_ESTIMATED_BYTES: u64 = 32_400_000; // ~30.9 MB

#[cfg(all(target_os = "macos", target_arch = "aarch64"))]
const BIN_URL: &str = "https://github.com/k2-fsa/sherpa-onnx/releases/download/v2.0.4/sherpa-onnx-v2.0.4-osx-arm64-shared-no-tts.tar.bz2";
#[cfg(all(target_os = "macos", target_arch = "aarch64"))]
const BIN_ESTIMATED_BYTES: u64 = 30_100_000; // ~28.7 MB

#[cfg(all(target_os = "macos", target_arch = "x86_64"))]
const BIN_URL: &str = "https://github.com/k2-fsa/sherpa-onnx/releases/download/v2.0.4/sherpa-onnx-v2.0.4-osx-x64-shared-no-tts.tar.bz2";
#[cfg(all(target_os = "macos", target_arch = "x86_64"))]
const BIN_ESTIMATED_BYTES: u64 = 33_900_000; // ~32.3 MB

#[cfg(not(any(
    all(target_os = "windows", target_arch = "x86_64"),
    all(target_os = "macos", target_arch = "aarch64"),
    all(target_os = "macos", target_arch = "x86_64")
)))]
const BIN_URL: &str = "";
#[cfg(not(any(
    all(target_os = "windows", target_arch = "x86_64"),
    all(target_os = "macos", target_arch = "aarch64"),
    all(target_os = "macos", target_arch = "x86_64")
)))]
const BIN_ESTIMATED_BYTES: u64 = 32_000_000;

const BINARY_NAME: &str = if cfg!(target_os = "windows") {
    "sherpa-onnx-offline.exe"
} else {
    "sherpa-onnx-offline"
};

#[derive(Serialize, Clone)]
pub struct VoiceStatus {
    pub voice_dir: String,
    pub ready: bool,
    pub has_binary: bool,
    pub has_model: bool,
    pub has_tokens: bool,
    pub recording: bool,
    pub downloading: bool,
}

#[derive(Serialize, Clone)]
pub struct VoicePrepareProgress {
    pub stage: String,
    pub percent: u8,
    pub message: String,
}

#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct ResolvedVoicePaths {
    pub binary: Option<PathBuf>,
    pub model: Option<PathBuf>,
    pub tokens: Option<PathBuf>,
}

impl ResolvedVoicePaths {
    pub fn is_ready(&self) -> bool {
        self.binary.is_some() && self.model.is_some() && self.tokens.is_some()
    }
}

struct RecordedAudio {
    samples: Vec<f32>,
    sample_rate: u32,
    channels: u16,
}

struct ActiveRecording {
    stop_flag: Arc<AtomicBool>,
    handle: JoinHandle<Result<RecordedAudio, String>>,
}

/// 进程级语音状态：托管在 Tauri State 中
pub struct VoiceState {
    /// 录音中或转写中为 true；供 capture 窗口失焦事件检查，避免中途隐藏
    busy: Arc<AtomicBool>,
    recording: Arc<AtomicBool>,
    downloading: Arc<AtomicBool>,
    active: Mutex<Option<ActiveRecording>>,
}

impl VoiceState {
    pub fn new() -> Self {
        Self {
            busy: Arc::new(AtomicBool::new(false)),
            recording: Arc::new(AtomicBool::new(false)),
            downloading: Arc::new(AtomicBool::new(false)),
            active: Mutex::new(None),
        }
    }

    pub fn busy_flag(&self) -> Arc<AtomicBool> {
        Arc::clone(&self.busy)
    }
}

/// RAII 守卫：无论转写成功还是提前出错，确保退出时释放 busy 标志
struct FlagGuard(Arc<AtomicBool>);
impl Drop for FlagGuard {
    fn drop(&mut self) {
        self.0.store(false, Ordering::SeqCst);
    }
}

/// 临时文件守卫：转写结束立即清理临时 WAV
struct TempFileGuard(PathBuf);
impl Drop for TempFileGuard {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.0);
    }
}

// ── 目录与文件探测 ───────────────────────────────────────────────────────

fn default_voice_dir(app: &AppHandle) -> PathBuf {
    if cfg!(target_os = "windows") && Path::new(r"D:\tool").exists() {
        return PathBuf::from(r"D:\tool\motif-voice");
    }
    app.path()
        .app_data_dir()
        .map(|d| d.join("voice"))
        .unwrap_or_else(|_| PathBuf::from("motif-voice"))
}

fn current_voice_dir(app: &AppHandle) -> PathBuf {
    crate::read_config(app)
        .get("voice_dir")
        .and_then(|v| v.as_str())
        .filter(|s| !s.trim().is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| default_voice_dir(app))
}

/// 在指定目录中探测二进制、模型与词表（兼容平铺目录、`bin/` 子目录及单层解压子目录）
pub fn resolve_voice_paths(dir: &Path) -> ResolvedVoicePaths {
    let mut out = ResolvedVoicePaths::default();
    if !dir.exists() {
        return out;
    }

    // 1. 二进制：优先平铺，其次 bin/，最后单层子目录及其 bin/
    let bin_candidates = [dir.join(BINARY_NAME), dir.join("bin").join(BINARY_NAME)];
    out.binary = bin_candidates.into_iter().find(|p| p.is_file());
    if out.binary.is_none() {
        out.binary = find_in_subdirs(dir, &[BINARY_NAME, &format!("bin/{BINARY_NAME}")]);
    }

    // 2. 模型：优先平铺 model.int8.onnx，其次单层子目录
    let flat_model = dir.join("model.int8.onnx");
    if flat_model.is_file() {
        out.model = Some(flat_model);
    } else {
        out.model = find_in_subdirs(dir, &["model.int8.onnx"]);
    }

    // 3. 词表：优先与模型同目录，其次根目录，最后单层子目录
    if let Some(ref m) = out.model {
        if let Some(parent) = m.parent() {
            let sibling = parent.join("tokens.txt");
            if sibling.is_file() {
                out.tokens = Some(sibling);
            }
        }
    }
    if out.tokens.is_none() {
        let flat_tokens = dir.join("tokens.txt");
        if flat_tokens.is_file() {
            out.tokens = Some(flat_tokens);
        } else {
            out.tokens = find_in_subdirs(dir, &["tokens.txt"]);
        }
    }

    out
}

fn find_in_subdirs(dir: &Path, rel_candidates: &[&str]) -> Option<PathBuf> {
    let entries = fs::read_dir(dir).ok()?;
    for entry in entries.flatten() {
        let sub = entry.path();
        if !sub.is_dir() {
            continue;
        }
        // 跳过临时下载目录
        if entry
            .file_name()
            .to_str()
            .is_some_and(|n| n.starts_with('.'))
        {
            continue;
        }
        for rel in rel_candidates {
            let cand = sub.join(rel);
            if cand.is_file() {
                return Some(cand);
            }
        }
    }
    None
}

fn build_status(app: &AppHandle, state: &VoiceState) -> VoiceStatus {
    let dir = current_voice_dir(app);
    let paths = resolve_voice_paths(&dir);
    VoiceStatus {
        voice_dir: dir.to_string_lossy().to_string(),
        ready: paths.is_ready(),
        has_binary: paths.binary.is_some(),
        has_model: paths.model.is_some(),
        has_tokens: paths.tokens.is_some(),
        recording: state.recording.load(Ordering::SeqCst),
        downloading: state.downloading.load(Ordering::SeqCst),
    }
}

// ── 音频处理：单声道混音、线性重采样、16kHz 16-bit PCM WAV 编码 ────────

/// 将交错多声道样本混音为单声道
pub fn mix_to_mono(samples: &[f32], channels: u16) -> Vec<f32> {
    let ch = channels.max(1) as usize;
    if ch == 1 {
        return samples.to_vec();
    }
    let frames = samples.len() / ch;
    let mut mono = Vec::with_capacity(frames);
    for frame in samples.chunks_exact(ch) {
        let sum: f32 = frame.iter().copied().sum();
        mono.push(sum / ch as f32);
    }
    mono
}

/// 线性重采样（对 16kHz 语音识别已足够且零额外依赖）
pub fn resample_linear(input: &[f32], src_rate: u32, dst_rate: u32) -> Vec<f32> {
    if input.is_empty() || src_rate == 0 || dst_rate == 0 {
        return Vec::new();
    }
    if src_rate == dst_rate {
        return input.to_vec();
    }
    let out_len = ((input.len() as f64) * (dst_rate as f64) / (src_rate as f64)).round() as usize;
    if out_len == 0 {
        return Vec::new();
    }
    let ratio = src_rate as f64 / dst_rate as f64;
    let last_idx = input.len() - 1;
    let mut out = Vec::with_capacity(out_len);
    for i in 0..out_len {
        let src_pos = i as f64 * ratio;
        let idx = (src_pos.floor() as usize).min(last_idx);
        let next = (idx + 1).min(last_idx);
        let frac = (src_pos - idx as f64) as f32;
        let v = input[idx] + (input[next] - input[idx]) * frac;
        out.push(v);
    }
    out
}

/// 写出 16kHz 16-bit mono PCM WAV
pub fn write_wav_16k_mono(path: &Path, mono_16k: &[f32]) -> Result<(), String> {
    let spec = hound::WavSpec {
        channels: 1,
        sample_rate: TARGET_SAMPLE_RATE,
        bits_per_sample: 16,
        sample_format: hound::SampleFormat::Int,
    };
    let mut writer =
        hound::WavWriter::create(path, spec).map_err(|e| format!("创建临时音频文件失败: {e}"))?;
    for &sample in mono_16k {
        let clamped = sample.clamp(-1.0, 1.0);
        let pcm = (clamped * i16::MAX as f32).round() as i16;
        writer
            .write_sample(pcm)
            .map_err(|e| format!("写入音频采样失败: {e}"))?;
    }
    writer
        .finalize()
        .map_err(|e| format!("完成音频文件写入失败: {e}"))?;
    Ok(())
}

// ── SenseVoice / sherpa-onnx-offline 输出解析与标签清洗 ──────────────────

/// 剥离 SenseVoice 特殊标签，如 `<|zh|>`, `<|NEUTRAL|>`, `<|Speech|>`, `<|withitn|>`
pub fn strip_sensevoice_tags(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut rest = input;
    while let Some(start) = rest.find("<|") {
        out.push_str(&rest[..start]);
        let after = &rest[start + 2..];
        if let Some(end) = after.find("|>") {
            rest = &after[end + 2..];
        } else {
            // 未闭合标签原样保留，避免误删正常内容
            out.push_str(&rest[start..]);
            return out.trim().to_string();
        }
    }
    out.push_str(rest);
    // 折叠连续多余空格并去首尾空白
    out.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// 尝试从一行文本中提取 sherpa-onnx 输出的 JSON `"text"` 字段
fn extract_json_text(line: &str) -> Option<String> {
    let trimmed = line.trim();
    if !trimmed.starts_with('{') || !trimmed.ends_with('}') {
        return None;
    }
    let val: serde_json::Value = serde_json::from_str(trimmed).ok()?;
    let text = val.get("text")?.as_str()?;
    Some(strip_sensevoice_tags(text))
}

fn is_sherpa_log_line(line: &str) -> bool {
    let t = line.trim();
    if t.is_empty() || t == "----" {
        return true;
    }
    t.starts_with("OfflineRecognizerConfig(")
        || t.starts_with("Creating recognizer")
        || t.starts_with("recognizer created in")
        || t.starts_with("Started")
        || t.starts_with("Done!")
        || t.starts_with("num threads:")
        || t.starts_with("decoding method:")
        || t.starts_with("Elapsed seconds:")
        || t.starts_with("Real time factor")
        || t.starts_with("First run RTF:")
        || t.contains("parse-options.cc:")
        || t.ends_with(".wav")
}

/// 解析 `sherpa-onnx-offline` 的 stdout / stderr，返回干净转写文本。
///
/// `sherpa-onnx` v2.x 在 stdout 打印单行 JSON（含 `"text"` 字段），日志全在 stderr；
/// 旧版可能把 JSON 或纯文本打到 stderr，这里同时兼容两种格式。
pub fn parse_sherpa_output(stdout: &str, stderr: &str) -> String {
    // 1. 优先从 stdout 找 JSON 行（从后往前，防止未来有前置输出）
    for line in stdout.lines().rev() {
        if let Some(text) = extract_json_text(line) {
            return text;
        }
    }
    // 2. 其次兼容把 JSON 打到 stderr 的版本
    for line in stderr.lines().rev() {
        if let Some(text) = extract_json_text(line) {
            return text;
        }
    }
    // 3. 纯文本兜底：过滤已知日志行，拼接非空正文并清洗标签
    let mut parts = Vec::new();
    for line in stdout.lines() {
        let trimmed = line.trim();
        if !is_sherpa_log_line(trimmed) {
            let cleaned = strip_sensevoice_tags(trimmed);
            if !cleaned.is_empty() {
                parts.push(cleaned);
            }
        }
    }
    parts.join(" ")
}

/// 调用 `sherpa-onnx-offline` 对 16kHz mono WAV 文件进行离线转写
pub fn transcribe_wav(paths: &ResolvedVoicePaths, wav_path: &Path) -> Result<String, String> {
    let bin = paths
        .binary
        .as_ref()
        .ok_or_else(|| "VOICE_NOT_READY".to_string())?;
    let model = paths
        .model
        .as_ref()
        .ok_or_else(|| "VOICE_NOT_READY".to_string())?;
    let tokens = paths
        .tokens
        .as_ref()
        .ok_or_else(|| "VOICE_NOT_READY".to_string())?;

    let mut cmd = Command::new(bin);
    cmd.arg(format!("--tokens={}", tokens.display()))
        .arg(format!("--sense-voice-model={}", model.display()))
        .arg("--sense-voice-use-itn=true")
        .arg("--num-threads=4")
        .arg(wav_path)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());

    #[cfg(target_os = "windows")]
    cmd.creation_flags(CREATE_NO_WINDOW);

    let output = cmd
        .output()
        .map_err(|e| format!("启动语音识别程序失败: {e}"))?;

    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);

    if !output.status.success() {
        let brief = stderr
            .lines()
            .rev()
            .find(|l| !l.trim().is_empty())
            .unwrap_or("unknown error");
        return Err(format!("语音识别失败 ({}): {brief}", output.status));
    }

    Ok(parse_sherpa_output(&stdout, &stderr))
}

// ── 下载与解压（全部走系统自带 curl + tar，零 C 编译依赖，绝不碰 C 盘）────

fn configure_hidden_command(cmd: &mut Command) {
    cmd.stdin(Stdio::null());
    #[cfg(target_os = "windows")]
    cmd.creation_flags(CREATE_NO_WINDOW);
}

fn emit_progress(app: &AppHandle, stage: &str, percent: u8, message: &str) {
    let _ = app.emit(
        "voice-prepare-progress",
        VoicePrepareProgress {
            stage: stage.to_string(),
            percent,
            message: message.to_string(),
        },
    );
}

fn download_with_progress(
    app: &AppHandle,
    url: &str,
    dest: &Path,
    stage: &str,
    estimated_bytes: u64,
    start_pct: u8,
    end_pct: u8,
) -> Result<(), String> {
    let _ = fs::remove_file(dest);
    let mut cmd = Command::new("curl");
    cmd.args(["-fSL", "--retry", "3", "--connect-timeout", "20", "-o"])
        .arg(dest)
        .arg(url)
        .stdout(Stdio::null())
        .stderr(Stdio::piped());
    configure_hidden_command(&mut cmd);

    let mut child = cmd
        .spawn()
        .map_err(|e| format!("无法启动下载工具 curl: {e}"))?;

    let span = (end_pct.saturating_sub(start_pct)) as f64;
    loop {
        match child.try_wait().map_err(|e| e.to_string())? {
            Some(status) => {
                if !status.success() {
                    let mut err_buf = String::new();
                    if let Some(mut se) = child.stderr.take() {
                        use std::io::Read;
                        let _ = se.read_to_string(&mut err_buf);
                    }
                    let msg = err_buf
                        .lines()
                        .rev()
                        .find(|l| !l.trim().is_empty())
                        .unwrap_or("网络错误");
                    return Err(format!("下载失败: {msg}"));
                }
                emit_progress(app, stage, end_pct, "");
                return Ok(());
            }
            None => {
                let got = fs::metadata(dest).map(|m| m.len()).unwrap_or(0);
                let ratio = (got as f64 / estimated_bytes.max(1) as f64).min(0.98);
                let pct = start_pct + (ratio * span).round() as u8;
                let mb = got as f64 / (1024.0 * 1024.0);
                emit_progress(app, stage, pct, &format!("{mb:.1} MB"));
                thread::sleep(Duration::from_millis(300));
            }
        }
    }
}

fn extract_tar_bz2(archive: &Path, dest: &Path) -> Result<(), String> {
    fs::create_dir_all(dest).map_err(|e| e.to_string())?;
    let mut cmd = Command::new("tar");
    cmd.arg("-xjf")
        .arg(archive)
        .arg("-C")
        .arg(dest)
        .stdout(Stdio::null())
        .stderr(Stdio::piped());
    configure_hidden_command(&mut cmd);

    let out = cmd
        .output()
        .map_err(|e| format!("无法启动解压工具 tar: {e}"))?;
    if !out.status.success() {
        let err = String::from_utf8_lossy(&out.stderr);
        return Err(format!("解压失败: {}", err.trim()));
    }
    Ok(())
}

fn first_subdir(dir: &Path) -> Option<PathBuf> {
    fs::read_dir(dir)
        .ok()?
        .flatten()
        .map(|e| e.path())
        .find(|p| p.is_dir())
}

#[cfg(unix)]
fn ensure_executable(path: &Path) -> Result<(), String> {
    use std::os::unix::fs::PermissionsExt;
    let mut perms = fs::metadata(path)
        .map_err(|e| e.to_string())?
        .permissions();
    perms.set_mode(0o755);
    fs::set_permissions(path, perms).map_err(|e| e.to_string())
}

fn install_binary_from_extracted(extracted_root: &Path, voice_dir: &Path) -> Result<(), String> {
    let top = first_subdir(extracted_root).unwrap_or_else(|| extracted_root.to_path_buf());
    let src_bin_dir = top.join("bin");
    let src_bin = src_bin_dir.join(BINARY_NAME);
    if !src_bin.is_file() {
        return Err(format!("压缩包中未找到 {BINARY_NAME}"));
    }

    #[cfg(target_os = "windows")]
    {
        fs::copy(&src_bin, voice_dir.join(BINARY_NAME)).map_err(|e| e.to_string())?;
        // Windows 需把同目录 onnxruntime*.dll 一并拷到可执行文件旁
        if let Ok(entries) = fs::read_dir(&src_bin_dir) {
            for ent in entries.flatten() {
                let p = ent.path();
                if p.extension().and_then(|e| e.to_str()) == Some("dll") {
                    if let Some(name) = p.file_name() {
                        fs::copy(&p, voice_dir.join(name)).map_err(|e| e.to_string())?;
                    }
                }
            }
        }
    }

    #[cfg(not(target_os = "windows"))]
    {
        // macOS 共享库使用 @loader_path/../lib，因此保留 bin/ + lib/ 结构
        let dst_bin_dir = voice_dir.join("bin");
        let dst_lib_dir = voice_dir.join("lib");
        fs::create_dir_all(&dst_bin_dir).map_err(|e| e.to_string())?;
        fs::create_dir_all(&dst_lib_dir).map_err(|e| e.to_string())?;
        let dst_bin = dst_bin_dir.join(BINARY_NAME);
        fs::copy(&src_bin, &dst_bin).map_err(|e| e.to_string())?;
        ensure_executable(&dst_bin)?;

        let src_lib_dir = top.join("lib");
        if let Ok(entries) = fs::read_dir(&src_lib_dir) {
            for ent in entries.flatten() {
                let p = ent.path();
                let is_dylib = p
                    .file_name()
                    .and_then(|n| n.to_str())
                    .is_some_and(|n| n.contains(".dylib") || n.contains(".so"));
                if p.is_file() && is_dylib {
                    if let Some(name) = p.file_name() {
                        fs::copy(&p, dst_lib_dir.join(name)).map_err(|e| e.to_string())?;
                    }
                }
            }
        }
    }

    Ok(())
}

fn install_model_from_extracted(extracted_root: &Path, voice_dir: &Path) -> Result<(), String> {
    let top = first_subdir(extracted_root).unwrap_or_else(|| extracted_root.to_path_buf());
    let src_model = top.join("model.int8.onnx");
    let src_tokens = top.join("tokens.txt");
    if !src_model.is_file() || !src_tokens.is_file() {
        return Err("模型压缩包中未找到 model.int8.onnx 或 tokens.txt".to_string());
    }
    fs::copy(&src_model, voice_dir.join("model.int8.onnx")).map_err(|e| e.to_string())?;
    fs::copy(&src_tokens, voice_dir.join("tokens.txt")).map_err(|e| e.to_string())?;
    Ok(())
}

// ── Tauri Commands ───────────────────────────────────────────────────────

#[tauri::command]
pub fn voice_get_status(app: AppHandle) -> Result<VoiceStatus, String> {
    let state = app.state::<VoiceState>();
    Ok(build_status(&app, &state))
}

#[tauri::command]
pub fn voice_set_dir(app: AppHandle, path: String) -> Result<VoiceStatus, String> {
    let trimmed = path.trim();
    if trimmed.is_empty() {
        return Err("目录路径不能为空".to_string());
    }
    fs::create_dir_all(trimmed).map_err(|e| format!("无法创建目录: {e}"))?;
    crate::write_config_key(
        &app,
        "voice_dir",
        serde_json::Value::String(trimmed.to_string()),
    )?;
    let state = app.state::<VoiceState>();
    Ok(build_status(&app, &state))
}

#[tauri::command]
pub async fn voice_prepare_models(app: AppHandle) -> Result<VoiceStatus, String> {
    let state = app.state::<VoiceState>();
    if state
        .downloading
        .compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst)
        .is_err()
    {
        return Err("正在准备模型，请稍候".to_string());
    }

    let dl_flag = Arc::clone(&state.downloading);
    let app_clone = app.clone();

    let res = tauri::async_runtime::spawn_blocking(move || -> Result<(), String> {
        let _guard = FlagGuard(dl_flag);
        let dir = current_voice_dir(&app_clone);
        fs::create_dir_all(&dir).map_err(|e| format!("无法创建语音目录: {e}"))?;
        let current = resolve_voice_paths(&dir);
        if current.is_ready() {
            emit_progress(&app_clone, "done", 100, "");
            return Ok(());
        }

        let tmp_dir = dir.join(".tmp-download");
        let _ = fs::remove_dir_all(&tmp_dir);
        fs::create_dir_all(&tmp_dir).map_err(|e| e.to_string())?;

        // 1. 若缺少 sherpa-onnx-offline，则下载对应平台包
        if current.binary.is_none() {
            if BIN_URL.is_empty() {
                let _ = fs::remove_dir_all(&tmp_dir);
                return Err(format!(
                    "当前平台暂不支持自动下载 sherpa-onnx ({SHERPA_VERSION})，请手动放入目录"
                ));
            }
            let bin_arc = tmp_dir.join("bin.tar.bz2");
            emit_progress(&app_clone, "binary", 2, "");
            download_with_progress(
                &app_clone,
                BIN_URL,
                &bin_arc,
                "binary",
                BIN_ESTIMATED_BYTES,
                2,
                22,
            )?;
            emit_progress(&app_clone, "extracting", 24, "");
            let bin_ext = tmp_dir.join("bin_ext");
            extract_tar_bz2(&bin_arc, &bin_ext)?;
            install_binary_from_extracted(&bin_ext, &dir)?;
            let _ = fs::remove_file(&bin_arc);
            let _ = fs::remove_dir_all(&bin_ext);
        }

        // 2. 若缺少模型或词表，则下载 SenseVoice-Small int8
        if current.model.is_none() || current.tokens.is_none() {
            let model_arc = tmp_dir.join("model.tar.bz2");
            emit_progress(&app_clone, "model", 26, "");
            download_with_progress(
                &app_clone,
                MODEL_URL,
                &model_arc,
                "model",
                MODEL_ESTIMATED_BYTES,
                26,
                92,
            )?;
            emit_progress(&app_clone, "extracting", 94, "");
            let model_ext = tmp_dir.join("model_ext");
            extract_tar_bz2(&model_arc, &model_ext)?;
            install_model_from_extracted(&model_ext, &dir)?;
        }

        let _ = fs::remove_dir_all(&tmp_dir);
        emit_progress(&app_clone, "done", 100, "");
        Ok(())
    })
    .await
    .map_err(|e| format!("后台任务异常: {e}"))?;

    res?;
    Ok(build_status(&app, &state))
}

#[tauri::command]
pub fn voice_start_recording(app: AppHandle) -> Result<(), String> {
    let state = app.state::<VoiceState>();
    let dir = current_voice_dir(&app);
    let paths = resolve_voice_paths(&dir);
    if !paths.is_ready() {
        return Err("VOICE_NOT_READY".to_string());
    }

    if state
        .busy
        .compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst)
        .is_err()
    {
        return Err("正在录音或转写中".to_string());
    }

    let stop_flag = Arc::new(AtomicBool::new(false));
    let stop_for_thread = Arc::clone(&stop_flag);
    let (ready_tx, ready_rx) = mpsc::sync_channel::<Result<(), String>>(1);

    let handle = thread::spawn(move || -> Result<RecordedAudio, String> {
        let host = cpal::default_host();
        let Some(device) = host.default_input_device() else {
            let err = "未检测到可用麦克风".to_string();
            let _ = ready_tx.send(Err(err.clone()));
            return Err(err);
        };
        let config = match device.default_input_config() {
            Ok(c) => c,
            Err(e) => {
                let err = format!("读取麦克风配置失败: {e}");
                let _ = ready_tx.send(Err(err.clone()));
                return Err(err);
            }
        };

        let sample_rate = config.sample_rate().0;
        let channels = config.channels();
        let max_samples = sample_rate as usize * channels as usize * MAX_RECORDING_SECONDS;
        let buffer: Arc<Mutex<Vec<f32>>> = Arc::new(Mutex::new(Vec::with_capacity(
            sample_rate as usize * channels as usize * 10,
        )));

        let err_fn = |err| eprintln!("麦克风音频流错误: {err}");

        let stream_res = match config.sample_format() {
            SampleFormat::F32 => {
                let buf = Arc::clone(&buffer);
                device.build_input_stream(
                    &config.into(),
                    move |data: &[f32], _| {
                        if let Ok(mut b) = buf.lock() {
                            if b.len() < max_samples {
                                b.extend_from_slice(data);
                            }
                        }
                    },
                    err_fn,
                    None,
                )
            }
            SampleFormat::I16 => {
                let buf = Arc::clone(&buffer);
                device.build_input_stream(
                    &config.into(),
                    move |data: &[i16], _| {
                        if let Ok(mut b) = buf.lock() {
                            if b.len() < max_samples {
                                b.extend(data.iter().map(|&s| s as f32 / i16::MAX as f32));
                            }
                        }
                    },
                    err_fn,
                    None,
                )
            }
            SampleFormat::U16 => {
                let buf = Arc::clone(&buffer);
                device.build_input_stream(
                    &config.into(),
                    move |data: &[u16], _| {
                        if let Ok(mut b) = buf.lock() {
                            if b.len() < max_samples {
                                b.extend(
                                    data.iter()
                                        .map(|&s| (s as f32 - 32768.0) / 32768.0),
                                );
                            }
                        }
                    },
                    err_fn,
                    None,
                )
            }
            other => {
                let err = format!("不支持的麦克风采样格式: {other:?}");
                let _ = ready_tx.send(Err(err.clone()));
                return Err(err);
            }
        };

        let stream = match stream_res {
            Ok(s) => s,
            Err(e) => {
                let err = format!("打开麦克风失败（请检查系统权限）: {e}");
                let _ = ready_tx.send(Err(err.clone()));
                return Err(err);
            }
        };

        if let Err(e) = stream.play() {
            let err = format!("启动录音失败: {e}");
            let _ = ready_tx.send(Err(err.clone()));
            return Err(err);
        }

        let _ = ready_tx.send(Ok(()));

        while !stop_for_thread.load(Ordering::SeqCst) {
            thread::sleep(Duration::from_millis(25));
        }

        drop(stream);

        let samples = buffer
            .lock()
            .map(|mut b| std::mem::take(&mut *b))
            .unwrap_or_default();

        Ok(RecordedAudio {
            samples,
            sample_rate,
            channels,
        })
    });

    match ready_rx.recv_timeout(Duration::from_secs(5)) {
        Ok(Ok(())) => {
            state.recording.store(true, Ordering::SeqCst);
            let mut active = state.active.lock().map_err(|e| e.to_string())?;
            *active = Some(ActiveRecording { stop_flag, handle });
            Ok(())
        }
        Ok(Err(e)) => {
            state.busy.store(false, Ordering::SeqCst);
            Err(e)
        }
        Err(_) => {
            stop_flag.store(true, Ordering::SeqCst);
            state.busy.store(false, Ordering::SeqCst);
            Err("初始化麦克风超时".to_string())
        }
    }
}

#[tauri::command]
pub fn voice_cancel_recording(app: AppHandle) -> Result<(), String> {
    let state = app.state::<VoiceState>();
    let active = {
        let mut guard = state.active.lock().map_err(|e| e.to_string())?;
        guard.take()
    };
    state.recording.store(false, Ordering::SeqCst);
    if let Some(rec) = active {
        rec.stop_flag.store(true, Ordering::SeqCst);
        let _ = rec.handle.join();
        state.busy.store(false, Ordering::SeqCst);
    }
    Ok(())
}

#[tauri::command]
pub async fn voice_stop_and_transcribe(app: AppHandle) -> Result<String, String> {
    let state = app.state::<VoiceState>();
    let active = {
        let mut guard = state.active.lock().map_err(|e| e.to_string())?;
        guard.take()
    };
    state.recording.store(false, Ordering::SeqCst);

    let Some(rec) = active else {
        state.busy.store(false, Ordering::SeqCst);
        return Ok(String::new());
    };

    let busy_flag = Arc::clone(&state.busy);
    let voice_dir = current_voice_dir(&app);

    tauri::async_runtime::spawn_blocking(move || -> Result<String, String> {
        // 确保无论中途成败都释放 busy 标志
        let _busy_guard = FlagGuard(busy_flag);

        rec.stop_flag.store(true, Ordering::SeqCst);
        let audio = rec
            .handle
            .join()
            .map_err(|_| "录音线程异常退出".to_string())??;

        let mono = mix_to_mono(&audio.samples, audio.channels);
        let mono_16k = resample_linear(&mono, audio.sample_rate, TARGET_SAMPLE_RATE);

        let duration_sec = mono_16k.len() as f32 / TARGET_SAMPLE_RATE as f32;
        if duration_sec < MIN_RECORDING_SECONDS {
            return Ok(String::new());
        }

        let paths = resolve_voice_paths(&voice_dir);
        if !paths.is_ready() {
            return Err("VOICE_NOT_READY".to_string());
        }

        // 临时 WAV 写在 voice_dir（Windows 默认 D 盘），绝不占用 C 盘临时目录
        fs::create_dir_all(&voice_dir).map_err(|e| e.to_string())?;
        let ts = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_millis())
            .unwrap_or(0);
        let wav_path = voice_dir.join(format!(".motif-rec-{}-{}.wav", std::process::id(), ts));
        let _wav_guard = TempFileGuard(wav_path.clone());

        write_wav_16k_mono(&wav_path, &mono_16k)?;
        transcribe_wav(&paths, &wav_path)
    })
    .await
    .map_err(|e| format!("转写任务异常: {e}"))?
}

// ── 单元测试 ─────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_mix_to_mono_stereo_and_mono() {
        let mono_in = vec![0.25, -0.5, 0.75];
        assert_eq!(mix_to_mono(&mono_in, 1), mono_in);

        let stereo_in = vec![0.2, 0.6, -0.4, 0.4, 1.0, -0.2];
        let mixed = mix_to_mono(&stereo_in, 2);
        assert_eq!(mixed.len(), 3);
        assert!((mixed[0] - 0.4).abs() < 1e-6);
        assert!((mixed[1] - 0.0).abs() < 1e-6);
        assert!((mixed[2] - 0.4).abs() < 1e-6);
    }

    #[test]
    fn test_resample_linear_48k_and_44100_to_16k() {
        // 48kHz → 16kHz（3:1 下采样）
        let src_48k: Vec<f32> = (0..4800).map(|i| (i as f32 / 4800.0).sin()).collect();
        let dst_16k = resample_linear(&src_48k, 48_000, 16_000);
        assert_eq!(dst_16k.len(), 1600);
        assert!((dst_16k[0] - src_48k[0]).abs() < 1e-5);

        // 44.1kHz → 16kHz
        let src_44k = vec![0.5_f32; 4410];
        let dst = resample_linear(&src_44k, 44_100, 16_000);
        assert_eq!(dst.len(), 1600);
        assert!(dst.iter().all(|&v| (v - 0.5).abs() < 1e-5));

        // 同采样率直通
        let same = resample_linear(&[0.1, -0.2], 16_000, 16_000);
        assert_eq!(same, vec![0.1, -0.2]);
    }

    #[test]
    fn test_write_wav_16k_mono_pcm() {
        let dir = std::env::temp_dir().join(format!("motif-wav-test-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let wav_path = dir.join("sample.wav");

        let samples = vec![0.0_f32, 0.5, -0.5, 1.5, -1.5];
        write_wav_16k_mono(&wav_path, &samples).unwrap();

        let mut reader = hound::WavReader::open(&wav_path).unwrap();
        let spec = reader.spec();
        assert_eq!(spec.channels, 1);
        assert_eq!(spec.sample_rate, 16_000);
        assert_eq!(spec.bits_per_sample, 16);
        assert_eq!(spec.sample_format, hound::SampleFormat::Int);

        let decoded: Vec<i16> = reader.samples::<i16>().map(|s| s.unwrap()).collect();
        assert_eq!(decoded.len(), 5);
        assert_eq!(decoded[0], 0);
        assert!((decoded[1] - 16384).abs() <= 1);
        assert!((decoded[2] + 16384).abs() <= 1);
        assert_eq!(decoded[3], i16::MAX);
        assert_eq!(decoded[4], -i16::MAX);

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_strip_sensevoice_tags() {
        let raw = "<|zh|><|NEUTRAL|><|Speech|><|withitn|>  Motif 加一个本地语音输入功能，支持 SenseVoice 模型。 ";
        assert_eq!(
            strip_sensevoice_tags(raw),
            "Motif 加一个本地语音输入功能，支持 SenseVoice 模型。"
        );

        let no_tags = "  hello   world  ";
        assert_eq!(strip_sensevoice_tags(no_tags), "hello world");
    }

    #[test]
    fn test_parse_sherpa_output_json_and_fallback() {
        // 真实 sherpa-onnx-offline v2.0.4 输出格式：JSON 在 stdout，日志在 stderr
        let stdout = r#"{"lang": "<|zh|>", "emotion": "<|NEUTRAL|>", "event": "<|Speech|>", "text": "<|zh|><|withitn|>Motif 加一个本地语音输入功能，支持 SenseVoice 模型。", "timestamps": [0.1, 0.2]}"#;
        let stderr = "Creating recognizer ...\nrecognizer created in 1.502 s\nStarted\nDone!\nElapsed seconds: 0.106 s\n";
        assert_eq!(
            parse_sherpa_output(stdout, stderr),
            "Motif 加一个本地语音输入功能，支持 SenseVoice 模型。"
        );

        // 兼容旧版 JSON 输出到 stderr
        let stderr_json = "Creating recognizer ...\n{\"text\": \"测试文本\", \"tokens\": []}\nDone!\n";
        assert_eq!(parse_sherpa_output("", stderr_json), "测试文本");

        // 纯文本兜底
        let plain_stdout = "Creating recognizer ...\n<|en|><|NEUTRAL|>hello motif\nElapsed seconds: 0.1 s\n";
        assert_eq!(parse_sherpa_output(plain_stdout, ""), "hello motif");
    }

    #[test]
    fn test_resolve_voice_paths_flat_and_nested() {
        let base = std::env::temp_dir().join(format!("motif-voice-paths-{}", std::process::id()));
        let _ = fs::remove_dir_all(&base);
        fs::create_dir_all(&base).unwrap();

        // 空目录未就绪
        assert!(!resolve_voice_paths(&base).is_ready());

        // 平铺布局
        fs::write(base.join(BINARY_NAME), b"bin").unwrap();
        fs::write(base.join("model.int8.onnx"), b"model").unwrap();
        fs::write(base.join("tokens.txt"), b"tokens").unwrap();
        let flat = resolve_voice_paths(&base);
        assert!(flat.is_ready());
        assert_eq!(flat.binary.unwrap(), base.join(BINARY_NAME));

        // 嵌套布局（如 macOS bin/ + 模型子目录）
        let nested = base.join("nested");
        fs::create_dir_all(nested.join("bin")).unwrap();
        fs::create_dir_all(nested.join("sense-voice")).unwrap();
        fs::write(nested.join("bin").join(BINARY_NAME), b"bin").unwrap();
        fs::write(nested.join("sense-voice").join("model.int8.onnx"), b"m").unwrap();
        fs::write(nested.join("sense-voice").join("tokens.txt"), b"t").unwrap();
        let res = resolve_voice_paths(&nested);
        assert!(res.is_ready());
        assert_eq!(res.binary.unwrap(), nested.join("bin").join(BINARY_NAME));

        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    #[ignore = "需要本机已准备好 D:\\tool\\motif-voice 与 MOTIF_TEST_WAV_48K"]
    fn test_e2e_real_audio_pipeline() {
        let voice_dir = PathBuf::from(
            std::env::var("MOTIF_VOICE_DIR").unwrap_or_else(|_| r"D:\tool\motif-voice".to_string()),
        );
        let src_wav = PathBuf::from(
            std::env::var("MOTIF_TEST_WAV_48K").expect("MOTIF_TEST_WAV_48K env var required"),
        );

        let paths = resolve_voice_paths(&voice_dir);
        assert!(paths.is_ready(), "voice_dir not ready: {paths:?}");

        let mut reader = hound::WavReader::open(&src_wav).expect("open source wav");
        let spec = reader.spec();
        let samples: Vec<f32> = reader
            .samples::<i16>()
            .map(|s| s.unwrap() as f32 / i16::MAX as f32)
            .collect();

        let mono = mix_to_mono(&samples, spec.channels);
        let mono_16k = resample_linear(&mono, spec.sample_rate, TARGET_SAMPLE_RATE);

        let out_wav = voice_dir.join(".e2e-resampled-16k.wav");
        let _guard = TempFileGuard(out_wav.clone());
        write_wav_16k_mono(&out_wav, &mono_16k).expect("write resampled 16k wav");

        let t0 = std::time::Instant::now();
        let text = transcribe_wav(&paths, &out_wav).expect("transcribe_wav");
        let elapsed = t0.elapsed();

        println!("E2E_TRANSCRIPT={text}");
        println!("E2E_ELAPSED_MS={}", elapsed.as_millis());
        assert!(!text.is_empty(), "transcript should not be empty");
        assert!(
            text.contains("本地语音") || text.contains("语音输入"),
            "unexpected transcript: {text}"
        );
    }
}
