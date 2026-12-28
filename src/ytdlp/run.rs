//! 다운로드 한 건. 재생목록이면 항목만 펼쳐 알리고 끝난다.

use std::io::{BufRead, BufReader, ErrorKind, Write};
use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::{Mutex, PoisonError};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use super::parse::{
    archive_ids, final_ext, friendly_error_with_code, is_retryable_stderr, numbered_template, parse_line, parse_probe,
    update_hint, Line, PlaylistEntry, Probe, ProgressMeter, PRINT_ARGS, PROBE_ARGS,
};
use super::process::{drain_stderr, run, KillGroup};
use crate::options::{ffmpeg_download_args, full_args, split_extra, AppSettings, DownloadOptions, PlaylistContext};

/// 영상 정보 조회 제한 시간. 넘기면 멈춘 것으로 보고 작업 슬롯을 돌려준다.
const PROBE_TIMEOUT: Duration = Duration::from_secs(60);
/// 일시적인 yt-dlp 로딩 실패 시 한 번 다시 시도하기 전 대기 시간.
const RETRY_DELAY: Duration = Duration::from_millis(500);
/// 진단 로그 최대 크기. 넘기면 비우고 새로 쓴다.
const MAX_LOG_BYTES: u64 = 256 * 1024;

/// 실행 파일 위치.
#[derive(Clone, Debug)]
pub struct Tools {
    pub ytdlp: PathBuf,
    /// `ffmpeg.exe` 가 든 폴더. 없으면 yt-dlp 가 PATH 에서 찾는다.
    pub ffmpeg_dir: Option<PathBuf>,
}

/// 다운로드를 누른 순간의 값으로 만든 작업.
#[derive(Clone, Debug)]
pub struct JobSpec {
    pub url: String,
    pub opts: DownloadOptions,
    pub settings: AppSettings,
    pub folder: String,
    /// 받은 기록 파일.
    pub archive: PathBuf,
    /// 재생목록에서 펼친 항목이면 그 자리. 항목은 정보 조회 없이 바로 받는다.
    pub playlist: Option<PlaylistContext>,
}

#[derive(Clone, Debug, PartialEq)]
pub enum Event {
    /// 추출기 이름과 영상 주소.
    Site { key: String, url: String },
    Title(String),
    /// 퍼센트, 상태 문구.
    Progress(f32, String),
    /// 저장된 파일 경로.
    Done(String),
    /// 이미 받은 기록이 있어 받지 않음.
    Skipped,
    Failed(String),
    /// 재생목록을 펼친 결과. 받을 항목과 받은 기록 때문에 건너뛴 개수.
    Expanded { title: String, entries: Vec<PlaylistEntry>, skipped: u32 },
}

fn missing() -> &'static str {
    crate::lang::tr("yt-dlp를 찾을 수 없음. 앱을 다시 설치하세요", "yt-dlp not found. Reinstall the app")
}

fn timed_out() -> &'static str {
    crate::lang::tr("영상 정보 확인 시간 초과. 다시 시도하세요", "Timed out loading video info. Try again")
}

fn spawn_error_message(err: &std::io::Error) -> String {
    if err.kind() == ErrorKind::NotFound {
        return missing().into();
    }
    let detail = err.to_string();
    crate::trf!("yt-dlp 실행 실패 ({detail})", "Couldn't run yt-dlp ({detail})")
}

/// 실패·재시도만 `%APPDATA%\QuickMedia\ytdlp.log` 에 남긴다. 쿠키·프록시·원본 링크 쿼리는 쓰지 않는다.
fn log_failure(phase: &str, ytdlp: &Path, url: &str, attempt: u8, detail: &str) {
    let base = crate::app_info::data_dir();
    let dir = if cfg!(debug_assertions) { base.with_file_name(format!("{}-dev", crate::app_info::NAME)) } else { base };
    if std::fs::create_dir_all(&dir).is_err() {
        return;
    }
    let path = dir.join("ytdlp.log");
    let too_big = std::fs::metadata(&path).is_ok_and(|m| m.len() > MAX_LOG_BYTES);
    let mut file = match std::fs::OpenOptions::new().create(true).write(true).truncate(too_big).append(!too_big).open(&path) {
        Ok(f) => f,
        Err(_) => return,
    };
    let ts = SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_secs());
    let host = crate::site::domain_of(url);
    let exe = ytdlp.file_name().map_or_else(String::new, |n| n.to_string_lossy().into_owned());
    let clean = detail.replace(['\r', '\n'], " ");
    let snippet: String = clean.chars().take(400).collect();
    let _ = writeln!(file, "[{ts}] {phase} attempt={attempt} exe={exe} host={host} {snippet}");
}

/// 한 건을 끝까지 돌린다. 마지막 이벤트는 `Done`/`Skipped`/`Failed`/`Expanded` 중 하나다.
pub fn run_job(spec: &JobSpec, tools: &Tools, group: &KillGroup, emit: &dyn Fn(Event)) {
    emit(job(spec, tools, group, emit));
}

fn job(spec: &JobSpec, tools: &Tools, group: &KillGroup, emit: &dyn Fn(Event)) -> Event {
    if !tools.ytdlp.is_file() {
        return Event::Failed(missing().into());
    }
    let archive = spec.archive.to_string_lossy();
    let mut args = full_args(&spec.opts, &spec.settings, &spec.folder, &archive, spec.playlist.as_ref());

    // 다 받을 때까지 쥐고 있는다
    let mut _claim = None;
    if spec.playlist.is_none() {
        match probe(spec, tools, group, &args) {
            Err(message) => return Event::Failed(message),
            Ok(Probe::Playlist { title, site_key, webpage_url, entries, skipped }) => {
                emit(Event::Site { key: site_key, url: webpage_url });
                return Event::Expanded { title, entries, skipped };
            }
            Ok(Probe::Single { title, site_key, webpage_url, filename, archive_id }) => {
                emit(Event::Site { key: site_key, url: webpage_url });
                emit(Event::Title(title));
                if spec.opts.skip_archived && recorded(&spec.archive).contains(&archive_id) {
                    return Event::Skipped;
                }
                if let (false, Some(filename)) = (spec.settings.overwrite, filename) {
                    // 앱이 넣은 첫 -o. 고급 옵션에 -o 가 또 있으면 yt-dlp 는 그쪽을 쓴다.
                    if let Some(i) = args.iter().position(|a| a == "-o") {
                        let (template, claim) = claim_name(&args[i + 1], &filename, &final_ext(&spec.opts));
                        args[i + 1] = template;
                        _claim = Some(claim);
                    }
                }
            }
        }
    }
    download(spec, tools, group, args, emit)
}

/// 지금 받고 있는 파일들(확장자 없는 경로, 소문자).
static CLAIMED: Mutex<Option<HashSet<PathBuf>>> = Mutex::new(None);

/// 받는 동안 잡아 둔 파일 이름. 버리면 풀린다.
struct Claim(PathBuf);

impl Drop for Claim {
    fn drop(&mut self) {
        if let Some(set) = CLAIMED.lock().unwrap_or_else(PoisonError::into_inner).as_mut() {
            set.remove(&self.0);
        }
    }
}

fn claim_key(path: &Path) -> PathBuf {
    path.with_extension("").to_string_lossy().to_lowercase().into()
}

/// 디스크에 있는 이름뿐 아니라 다른 작업이 받고 있는 이름도 피해 번호를 붙인다.
/// 그러지 않으면 같은 영상을 함께 받을 때 늦게 끝난 쪽이 먼저 받은 파일을 덮어쓴다.
fn claim_name(template: &str, filename: &str, final_ext: &str) -> (String, Claim) {
    let mut guard = CLAIMED.lock().unwrap_or_else(PoisonError::into_inner);
    let claimed = guard.get_or_insert_with(HashSet::new);
    // 고른 이름은 마지막으로 비어 있다고 답한 경로다
    let free = std::cell::RefCell::new(PathBuf::from(filename));
    let template = numbered_template(template, filename, final_ext, &|p| {
        let taken = p.exists() || claimed.contains(&claim_key(p));
        if !taken {
            *free.borrow_mut() = p.to_path_buf();
        }
        taken
    });
    let key = claim_key(&free.into_inner());
    claimed.insert(key.clone());
    (template, Claim(key))
}

fn recorded(archive: &Path) -> HashSet<String> {
    archive_ids(&std::fs::read_to_string(archive).unwrap_or_default())
}

/// 제목·사이트·재생목록 여부를 알아본다. 받은 기록은 넘기지 않고 직접 대조해 건너뛴 개수를 센다.
/// yt-dlp(PyInstaller)가 일시적으로 로딩에 실패하면 한 번 다시 시도한다.
fn probe(spec: &JobSpec, tools: &Tools, group: &KillGroup, args: &[String]) -> Result<Probe, String> {
    let mut probe_args: Vec<&str> = Vec::new();
    let mut skip = false;
    for arg in args {
        if skip {
            skip = false;
        } else if arg == "--download-archive" {
            skip = true;
        } else {
            probe_args.push(arg);
        }
    }
    let ids = if spec.opts.skip_archived { recorded(&spec.archive) } else { Default::default() };
    for attempt in 1..=2u8 {
        let mut cmd = Command::new(&tools.ytdlp);
        cmd.args(&probe_args).args(PROBE_ARGS).arg("--").arg(&spec.url);
        let out = match run(group, &mut cmd, Some(PROBE_TIMEOUT)) {
            Ok(Some(out)) => out,
            Ok(None) => {
                log_failure("probe", &tools.ytdlp, &spec.url, attempt, "timeout");
                return Err(timed_out().into());
            }
            Err(err) => {
                log_failure("probe", &tools.ytdlp, &spec.url, attempt, &format!("spawn_err={err}"));
                if attempt == 1 && err.kind() != ErrorKind::NotFound {
                    std::thread::sleep(RETRY_DELAY);
                    continue;
                }
                return Err(spawn_error_message(&err));
            }
        };
        match parse_probe(&out.stdout, &spec.url, &|id| ids.contains(id)) {
            Ok(found) if out.success => return Ok(found),
            Err(parse_err) if out.success => {
                log_failure(
                    "probe",
                    &tools.ytdlp,
                    &spec.url,
                    attempt,
                    &format!("parse_err={parse_err} out_len={} stderr={}", out.stdout.len(), out.stderr.trim()),
                );
                if attempt == 1 {
                    std::thread::sleep(RETRY_DELAY);
                    continue;
                }
                return if out.stderr.trim().is_empty() {
                    Err(format!("{parse_err}{}", update_hint()))
                } else {
                    Err(friendly_error_with_code(&out.stderr, out.exit_code))
                };
            }
            _ => {
                log_failure(
                    "probe",
                    &tools.ytdlp,
                    &spec.url,
                    attempt,
                    &format!("exit={:?} out_len={} stderr={}", out.exit_code, out.stdout.len(), out.stderr.trim()),
                );
                if attempt == 1 && is_retryable_stderr(&out.stderr) {
                    std::thread::sleep(RETRY_DELAY);
                    continue;
                }
                return Err(friendly_error_with_code(&out.stderr, out.exit_code));
            }
        }
    }
    Err(missing().into())
}

fn download(spec: &JobSpec, tools: &Tools, group: &KillGroup, args: Vec<String>, emit: &dyn Fn(Event)) -> Event {
    for attempt in 1..=2u8 {
        let mut cmd = Command::new(&tools.ytdlp);
        cmd.args(ffmpeg_download_args(&spec.opts)).args(&args).args(PRINT_ARGS);
        if let Some(dir) = &tools.ffmpeg_dir {
            cmd.arg("--ffmpeg-location").arg(dir);
        }
        cmd.arg("--").arg(&spec.url);
        let mut child = match group.spawn(&mut cmd) {
            Ok(child) => child,
            Err(err) => {
                log_failure("download", &tools.ytdlp, &spec.url, attempt, &format!("spawn_err={err}"));
                if attempt == 1 && err.kind() != ErrorKind::NotFound {
                    std::thread::sleep(RETRY_DELAY);
                    continue;
                }
                return Event::Failed(spawn_error_message(&err));
            }
        };
        let stderr = drain_stderr(&mut child);
        let mut meter = ProgressMeter::new();
        let mut file = None;
        let mut saw_output = false;
        if let Some(stdout) = child.stdout.take() {
            let mut reader = BufReader::new(stdout);
            let mut bytes = Vec::new();
            while matches!(reader.read_until(b'\n', &mut bytes), Ok(n) if n > 0) {
                saw_output = true;
                let line = parse_line(&String::from_utf8_lossy(&bytes));
                bytes.clear();
                if let Line::File(path) = &line {
                    file = Some(path.clone());
                }
                if let Some((pct, status)) = meter.on_line(&line, Instant::now()) {
                    emit(Event::Progress(pct, status));
                }
            }
        }
        let status = child.wait().ok();
        let success = status.as_ref().is_some_and(|s| s.success());
        let exit_code = status.and_then(|s| s.code());
        let stderr = stderr.join().unwrap_or_default();
        if !success {
            log_failure(
                "download",
                &tools.ytdlp,
                &spec.url,
                attempt,
                &format!("exit={exit_code:?} saw_output={saw_output} stderr={}", stderr.trim()),
            );
            if attempt == 1 && !saw_output && is_retryable_stderr(&stderr) {
                std::thread::sleep(RETRY_DELAY);
                continue;
            }
        }
        return match (success, file) {
            (true, Some(path)) => Event::Done(path),
            // 받은 기록에 있거나 고급 옵션 때문에 받지 않았다
            (true, None) => Event::Skipped,
            (false, _) => Event::Failed(friendly_error_with_code(&stderr, exit_code)),
        };
    }
    Event::Failed(missing().into())
}

/// 고급 옵션을 yt-dlp 로 확인한다. 링크 없이 돌리면 옵션이 맞을 때 "링크가 없다" 는 오류만 난다.
/// 틀리면 화면 문구, 맞거나 확인하지 못했으면 `None`.
pub fn check_extra_args(tools: &Tools, group: &KillGroup, text: &str) -> Option<String> {
    let mut cmd = Command::new(&tools.ytdlp);
    cmd.arg("--ignore-config").args(split_extra(text));
    let out = run(group, &mut cmd, Some(Duration::from_secs(10))).ok()??;
    let error = out.stderr.lines().rev().find_map(|l| l.split_once("error: ").map(|(_, msg)| msg.trim().to_string()));
    match error {
        Some(msg) if msg.starts_with("You must provide at least one URL") => None,
        Some(msg) => Some(crate::trf!("고급 옵션 오류: {msg}", "Advanced options error: {msg}")),
        // 오류 없이 끝났다: --version, --help 처럼 받지 않고 끝내는 옵션
        None => Some(crate::lang::tr("고급 옵션 오류: 다운로드하지 않는 옵션 포함", "Advanced options error: includes an option that doesn't download").into()),
    }
}

/// `yt-dlp --version`.
pub fn ytdlp_version(path: &Path, group: &KillGroup) -> Option<String> {
    let mut cmd = Command::new(path);
    cmd.arg("--version");
    let out = run(group, &mut cmd, Some(Duration::from_secs(30))).ok()??;
    let version = out.stdout.trim().to_string();
    (out.success && !version.is_empty()).then_some(version)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_in_use_by_other_jobs_are_avoided() {
        let (template, name) = ("%(title)s.%(ext)s", "Z:\\없는 폴더\\Me.mp4");
        let (first, a) = claim_name(template, name, "mp4");
        let (second, b) = claim_name(template, name, "mp4");
        assert_eq!((first.as_str(), second.as_str()), (template, "%(title)s (1).%(ext)s"));
        // 끝난 작업의 이름은 다시 쓸 수 있고, 다른 작업의 이름은 그대로 잡혀 있다
        drop(a);
        let (third, _c) = claim_name(template, name, "mp4");
        let (fourth, _d) = claim_name(template, name, "mp4");
        assert_eq!((third.as_str(), fourth.as_str()), (template, "%(title)s (2).%(ext)s"));
        drop(b);
    }
}
