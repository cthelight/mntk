//! Short-term support for what mntk's own Matroska reader cannot do:
//! shelling out to `rustitles`.
//!
//! Two fallbacks live here, both producing an SRT that is stripped to
//! plain dialogue lines for the episode matcher:
//!
//! - [`bitmap_to_text`] OCRs a bitmap (PGS/VobSub) subtitle track with
//!   Tesseract;
//! - [`speech_to_text`] transcribes the file's audio track with Whisper
//!   (`--speech --vad`), for files that carry no subtitle track at all.
//!
//! OCR needs Tesseract installed on the machine; speech-to-text lets
//! rustitles download its Whisper (and VAD) models on first use.
//! [`Tool`] carries the binary and the tuning flags; unset tuning leaves
//! rustitles' own defaults in charge.

use std::path::{Path, PathBuf};
use std::process::Command;

use anyhow::{Context, Result, bail};

/// The rustitles binary plus the tuning mntk passes to it.
///
/// Every tuning field is optional — unset means rustitles' own default
/// applies. `workers` reaches both conversion modes (whisper inference
/// threads for `--speech`, Tesseract workers for OCR); `model_size` and
/// `asr_parallel` only mean something for speech.
pub struct Tool {
    /// The rustitles binary: a path, or a bare name resolved on the PATH.
    pub binary: PathBuf,
    /// `--workers N`: decoding threads. rustitles clamps to the logical
    /// core count — ggml's spin-waiting threads thrash when
    /// oversubscribed.
    pub workers: Option<usize>,
    /// `--model-size SIZE`: the whisper preset (tiny, base, small,
    /// medium, large, turbo), downloaded to rustitles' cache on first
    /// use.
    pub model_size: Option<String>,
    /// `--asr-parallel K`: concurrent voice-activity window workers;
    /// unset lets rustitles split the thread budget automatically.
    pub asr_parallel: Option<usize>,
}

impl Tool {
    /// A tool with rustitles' own settings for everything tunable.
    pub fn new(binary: impl Into<PathBuf>) -> Self {
        Self {
            binary: binary.into(),
            workers: None,
            model_size: None,
            asr_parallel: None,
        }
    }
}

/// Converts `file`'s bitmap subtitle track `track_number` to plain text by
/// shelling out to `rustitles`.
///
/// The track number is the MKV TrackNumber, which is exactly what
/// rustitles' `-t` takes; passing it avoids rustitles having to guess
/// between several bitmap tracks.
pub fn bitmap_to_text(file: &Path, track_number: u64, tool: &Tool) -> Result<String> {
    let mut args = vec!["-t".to_string(), track_number.to_string()];
    push_flag(&mut args, "--workers", tool.workers);
    run_rustitles(&tool.binary, file, "ocr", &args)
}

/// Transcribes `file`'s audio track `track_number` to plain text by
/// shelling out to `rustitles --speech`.
///
/// The track number is the MKV TrackNumber rustitles' `-t` takes, so
/// rustitles does not have to choose between several audio tracks
/// (commentary tracks and the like). `--vad` windows the decode through
/// voice-activity detection: episodes are routinely longer than the
/// ~10 minutes where plain whisper decoding drifts.
pub fn speech_to_text(file: &Path, track_number: u64, tool: &Tool) -> Result<String> {
    let mut args = vec![
        "--speech".to_string(),
        "-t".to_string(),
        track_number.to_string(),
        "--vad".to_string(),
    ];
    push_flag(&mut args, "--workers", tool.workers);
    push_flag(&mut args, "--model-size", tool.model_size.as_deref());
    push_flag(&mut args, "--asr-parallel", tool.asr_parallel);
    run_rustitles(&tool.binary, file, "speech", &args)
}

/// Appends `--flag value` to `args` when `value` is set.
fn push_flag(args: &mut Vec<String>, flag: &str, value: Option<impl ToString>) {
    if let Some(value) = value {
        args.push(flag.to_string());
        args.push(value.to_string());
    }
}

/// Runs `rustitles` on `file` with `mode_args` — the mode-specific flags
/// (track selection, `--speech`, `--vad`, tuning); `-f srt -o <temp>` is
/// appended. The SRT it writes is read, stripped to plain dialogue lines,
/// and the temporary file deleted.
///
/// `label` names the conversion in the temporary file's name
/// (`mntk-<label>-<pid>-<nanos>.srt`), so a leftover says what it was.
/// A missing binary is reported with a hint about `--rustitles`; a failing
/// conversion surfaces the tool's own stderr.
fn run_rustitles(
    rustitles: &Path,
    file: &Path,
    label: &str,
    mode_args: &[String],
) -> Result<String> {
    // Nanoseconds keep repeated conversions within one run apart.
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    let output_path =
        std::env::temp_dir().join(format!("mntk-{label}-{}-{nanos}.srt", std::process::id()));

    let result = Command::new(rustitles)
        .arg(file)
        .args(mode_args)
        .arg("-f")
        .arg("srt")
        .arg("-o")
        .arg(&output_path)
        .output();

    let output = match result {
        Ok(output) => output,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => bail!(
            "rustitles not found at {:?}: install rustitles, or pass --rustitles <PATH>",
            rustitles
        ),
        Err(error) => {
            bail!(
                "failed to run rustitles at {}: {error}",
                rustitles.display()
            );
        }
    };

    if !output.status.success() {
        let _ = std::fs::remove_file(&output_path);
        let detail = stderr_tail(&output.stderr);
        if detail.is_empty() {
            bail!(
                "rustitles failed to convert {} ({})",
                file.display(),
                output.status
            );
        }
        bail!("rustitles failed to convert {}: {detail}", file.display());
    }

    let srt = std::fs::read_to_string(&output_path).with_context(|| {
        format!(
            "rustitles wrote no readable output to {}",
            output_path.display()
        )
    })?;
    let _ = std::fs::remove_file(&output_path);

    let text = srt_to_plain_text(&srt);
    if text.trim().is_empty() {
        bail!("rustitles produced no subtitle text for {}", file.display());
    }
    Ok(text)
}

/// Strips an SRT file to its dialogue lines: cue numbers, timestamp lines,
/// and blank lines are dropped, and the rest is joined by newlines.
///
/// A line of only digits is always read as a cue number — dialogue that
/// consists solely of digits would be lost, which the SRT format makes
/// vanishingly rare in practice.
fn srt_to_plain_text(srt: &str) -> String {
    srt.lines()
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .filter(|line| !line.chars().all(|c| c.is_ascii_digit()))
        .filter(|line| !line.contains("-->"))
        .collect::<Vec<_>>()
        .join("\n")
}

/// The tail of a command's stderr: enough to explain a failure without
/// dumping progress spam.
fn stderr_tail(stderr: &[u8]) -> String {
    const LIMIT: usize = 400;
    let text = String::from_utf8_lossy(stderr);
    let text = text.trim();
    let count = text.chars().count();
    if count <= LIMIT {
        text.to_string()
    } else {
        let tail: String = text.chars().skip(count - LIMIT).collect();
        format!("...{tail}")
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    /// Held while a test shells out to a fake rustitles: the tests share
    /// the /tmp prefixes (`mntk-ocr-*`, `mntk-speech-*`), and parallel
    /// in-flight temp files would trip the leftover scans. Poisoning is
    /// ignored so a failed assertion does not cascade into the next test.
    fn shell_out_lock() -> std::sync::MutexGuard<'static, ()> {
        static LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());
        LOCK.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    #[test]
    fn srt_is_stripped_to_dialogue_lines() {
        let srt = "1\n00:00:01,000 --> 00:00:03,000\nI am the one\nwho knocks.\n\n2\n00:00:04,000 --> 00:00:05,000\nHello.\n";
        assert_eq!(srt_to_plain_text(srt), "I am the one\nwho knocks.\nHello.");
    }

    #[test]
    fn empty_srt_yields_no_text() {
        assert_eq!(srt_to_plain_text(""), "");
        assert_eq!(srt_to_plain_text("1\n00:00:01,000 --> 00:00:02,000\n"), "");
    }

    #[test]
    fn crlf_input_is_handled() {
        let srt = "1\r\n00:00:01,000 --> 00:00:02,000\r\nHi\r\n";
        assert_eq!(srt_to_plain_text(srt), "Hi");
    }

    #[test]
    fn stderr_tail_keeps_short_output_whole() {
        assert_eq!(stderr_tail(b"tesseract not found"), "tesseract not found");
        assert_eq!(stderr_tail(b""), "");
    }

    #[test]
    fn stderr_tail_truncates_long_output() {
        let long = "x".repeat(1000);
        let tail = stderr_tail(long.as_bytes());
        assert!(tail.starts_with("..."), "{tail}");
        assert_eq!(tail.chars().count(), 403);
    }

    /// A fake rustitles: a shell script running `script` as its body.
    #[cfg(unix)]
    fn fake_rustitles(dir: &Path, name: &str, script: &str) -> PathBuf {
        let path = dir.join(name);
        std::fs::write(&path, format!("#!/bin/sh\n{script}")).unwrap();
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
        path
    }

    /// The SRT the fake tools write — a `printf` format string.
    #[cfg(unix)]
    const FAKE_SRT: &str = r#"1\n00:00:01,000 --> 00:00:02,000\nFake subtitle text.\n"#;

    /// A fake rustitles that records its arguments, one per line, in
    /// `log`, and writes FAKE_SRT to the path given after -o.
    #[cfg(unix)]
    fn fake_rustitles_logging(dir: &Path, log: &Path) -> PathBuf {
        let script = format!(
            r#"out=""
prev=""
for arg in "$@"; do
  if [ "$prev" = "-o" ]; then out="$arg"; fi
  prev="$arg"
done
printf '%s\n' "$@" > '{}'
printf '{}' > "$out"
"#,
            log.display(),
            FAKE_SRT
        );
        fake_rustitles(dir, "fake-rustitles", &script)
    }

    /// The value following `flag` in a recorded argument list.
    fn flag_value<'a>(args: &[&'a str], flag: &str) -> Option<&'a str> {
        args.iter()
            .position(|arg| *arg == flag)
            .and_then(|index| args.get(index + 1))
            .copied()
    }

    #[test]
    #[cfg(unix)]
    fn bitmap_to_text_runs_the_tool_and_reads_its_output() {
        let _lock = shell_out_lock();
        let dir =
            std::env::temp_dir().join(format!("mntk-rustitles-itest-{}-ocr", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let binary = fake_rustitles_logging(&dir, &dir.join("args.log"));
        // A dummy input file: the fake tool never reads it.
        let input = dir.join("movie.mkv");
        std::fs::write(&input, b"not really a matroska file").unwrap();

        let text = bitmap_to_text(&input, 5, &Tool::new(binary)).unwrap();
        assert_eq!(text, "Fake subtitle text.");

        // The temporary SRT is cleaned up: no mntk-ocr-*.srt survives a
        // successful conversion.
        let leftovers: Vec<_> = std::fs::read_dir(std::env::temp_dir())
            .unwrap()
            .filter_map(Result::ok)
            .filter(|entry| {
                let name = entry.file_name().to_string_lossy().to_string();
                name.starts_with("mntk-ocr-") && name.ends_with(".srt")
            })
            .collect();
        assert!(
            leftovers.is_empty(),
            "temp files left behind: {leftovers:?}"
        );

        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    #[cfg(unix)]
    fn speech_to_text_transcribes_the_requested_track_with_vad() {
        let _lock = shell_out_lock();
        let dir = std::env::temp_dir().join(format!(
            "mntk-rustitles-itest-{}-speech",
            std::process::id()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let log = dir.join("args.log");
        let binary = fake_rustitles_logging(&dir, &log);
        // A dummy input file: the fake tool never reads it.
        let input = dir.join("episode.mkv");
        std::fs::write(&input, b"not really a matroska file").unwrap();

        let text = speech_to_text(&input, 2, &Tool::new(binary)).unwrap();
        assert_eq!(text, "Fake subtitle text.");

        // The tool ran in speech mode on the requested track, windowed by
        // VAD, writing SRT — and with no tuning flags, leaving rustitles'
        // own defaults in charge.
        let args = std::fs::read_to_string(&log).unwrap();
        let args: Vec<&str> = args.lines().collect();
        assert!(args.contains(&"--speech"), "args: {args:?}");
        assert!(args.contains(&"--vad"), "args: {args:?}");
        assert_eq!(flag_value(&args, "-t"), Some("2"), "args: {args:?}");
        assert!(!args.contains(&"--workers"), "args: {args:?}");
        assert!(!args.contains(&"--model-size"), "args: {args:?}");
        assert!(!args.contains(&"--asr-parallel"), "args: {args:?}");

        // The temporary SRT is cleaned up: no mntk-speech-*.srt survives a
        // successful conversion.
        let leftovers: Vec<_> = std::fs::read_dir(std::env::temp_dir())
            .unwrap()
            .filter_map(Result::ok)
            .filter(|entry| {
                let name = entry.file_name().to_string_lossy().to_string();
                name.starts_with("mntk-speech-") && name.ends_with(".srt")
            })
            .collect();
        assert!(
            leftovers.is_empty(),
            "temp files left behind: {leftovers:?}"
        );

        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    #[cfg(unix)]
    fn tuning_flags_reach_the_tool() {
        let _lock = shell_out_lock();
        // Speech: the worker budget, the model preset, and the VAD
        // parallelism all travel as `--flag value` pairs.
        let dir = std::env::temp_dir().join(format!(
            "mntk-rustitles-itest-{}-tune-speech",
            std::process::id()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let log = dir.join("args.log");
        let binary = fake_rustitles_logging(&dir, &log);
        let input = dir.join("episode.mkv");
        std::fs::write(&input, b"x").unwrap();
        let tool = Tool {
            binary,
            workers: Some(6),
            model_size: Some("small".to_string()),
            asr_parallel: Some(3),
        };
        speech_to_text(&input, 2, &tool).unwrap();

        let args = std::fs::read_to_string(&log).unwrap();
        let args: Vec<&str> = args.lines().collect();
        assert_eq!(flag_value(&args, "--workers"), Some("6"), "args: {args:?}");
        assert_eq!(
            flag_value(&args, "--model-size"),
            Some("small"),
            "args: {args:?}"
        );
        assert_eq!(
            flag_value(&args, "--asr-parallel"),
            Some("3"),
            "args: {args:?}"
        );
        std::fs::remove_dir_all(&dir).ok();

        // OCR: the worker budget applies there too; the speech-only
        // tuning flags have no counterpart.
        let dir = std::env::temp_dir().join(format!(
            "mntk-rustitles-itest-{}-tune-ocr",
            std::process::id()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let log = dir.join("args.log");
        let binary = fake_rustitles_logging(&dir, &log);
        // A fresh dummy input: the one from the speech half above lived
        // in a directory this test already removed.
        let input = dir.join("episode.mkv");
        std::fs::write(&input, b"x").unwrap();
        let tool = Tool {
            binary,
            workers: Some(4),
            model_size: None,
            asr_parallel: None,
        };
        bitmap_to_text(&input, 5, &tool).unwrap();

        let args = std::fs::read_to_string(&log).unwrap();
        let args: Vec<&str> = args.lines().collect();
        assert_eq!(flag_value(&args, "--workers"), Some("4"), "args: {args:?}");
        assert!(!args.contains(&"--speech"), "args: {args:?}");
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    #[cfg(unix)]
    fn a_failing_tool_surfaces_its_stderr() {
        let _lock = shell_out_lock();
        let dir = std::env::temp_dir().join(format!(
            "mntk-rustitles-itest-{}-failure",
            std::process::id()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let binary = fake_rustitles(
            &dir,
            "fake-rustitles",
            "echo 'tesseract not found' >&2\nexit 1\n",
        );
        let input = dir.join("movie.mkv");
        std::fs::write(&input, b"x").unwrap();

        let err = bitmap_to_text(&input, 5, &Tool::new(binary)).unwrap_err();
        assert!(err.to_string().contains("tesseract not found"), "{err:#}");

        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn a_missing_binary_is_reported_with_a_hint() {
        let missing = Tool::new("/nonexistent/rustitles");

        let err = bitmap_to_text(Path::new("movie.mkv"), 5, &missing).unwrap_err();
        let message = err.to_string();
        assert!(message.contains("--rustitles"), "{message}");

        let err = speech_to_text(Path::new("movie.mkv"), 5, &missing).unwrap_err();
        assert!(err.to_string().contains("--rustitles"), "{err:#}");
    }
}
