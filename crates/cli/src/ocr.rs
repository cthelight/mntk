//! Short-term OCR support: shelling out to `rustitles` for bitmap
//! (PGS/VobSub) subtitle tracks, which mntk's Matroska reader lists but
//! cannot decode itself.
//!
//! `rustitles` converts a track to SRT; this module runs it, strips the
//! SRT down to plain dialogue lines, and cleans up the temporary file.
//! The tool needs Tesseract installed on the machine.

use std::path::Path;
use std::process::Command;

use anyhow::{Context, Result, bail};

/// Converts `file`'s bitmap subtitle track `track_number` to plain text by
/// shelling out to `rustitles`.
///
/// The conversion writes a temporary SRT file, which is read, stripped to
/// plain dialogue lines, and deleted. A missing binary is reported with a
/// hint about `--rustitles`; a failing conversion surfaces the tool's own
/// stderr.
pub fn bitmap_to_text(file: &Path, track_number: u64, rustitles: &Path) -> Result<String> {
    // Nanoseconds keep repeated conversions within one run apart.
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    let output_path =
        std::env::temp_dir().join(format!("mntk-ocr-{}-{nanos}.srt", std::process::id()));

    // The track number is the MKV TrackNumber, which is exactly what
    // rustitles' -t takes; passing it avoids rustitles having to guess
    // between several bitmap tracks.
    let result = Command::new(rustitles)
        .arg(file)
        .arg("-t")
        .arg(track_number.to_string())
        .arg("-f")
        .arg("srt")
        .arg("-o")
        .arg(&output_path)
        .output();

    let output = match result {
        Ok(output) => output,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => bail!(
            "rustitles not found at {:?}: install rustitles (with Tesseract), \
             or pass --rustitles <PATH>",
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

    /// The script body that writes a known SRT to the path given after -o.
    #[cfg(unix)]
    const FAKE_SUCCESS: &str = r#"out=""
prev=""
for arg in "$@"; do
  if [ "$prev" = "-o" ]; then out="$arg"; fi
  prev="$arg"
done
printf '1\n00:00:01,000 --> 00:00:02,000\nFake OCR text.\n' > "$out"
"#;

    #[test]
    #[cfg(unix)]
    fn bitmap_to_text_runs_the_tool_and_reads_its_output() {
        let dir =
            std::env::temp_dir().join(format!("mntk-ocr-itest-{}-success", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let tool = fake_rustitles(&dir, "fake-rustitles", FAKE_SUCCESS);
        // A dummy input file: the fake tool never reads it.
        let input = dir.join("movie.mkv");
        std::fs::write(&input, b"not really a matroska file").unwrap();

        let text = bitmap_to_text(&input, 5, &tool).unwrap();
        assert_eq!(text, "Fake OCR text.");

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
    fn a_failing_tool_surfaces_its_stderr() {
        let dir =
            std::env::temp_dir().join(format!("mntk-ocr-itest-{}-failure", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let tool = fake_rustitles(
            &dir,
            "fake-rustitles",
            "echo 'tesseract not found' >&2\nexit 1\n",
        );
        let input = dir.join("movie.mkv");
        std::fs::write(&input, b"x").unwrap();

        let err = bitmap_to_text(&input, 5, &tool).unwrap_err();
        assert!(err.to_string().contains("tesseract not found"), "{err:#}");

        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn a_missing_binary_is_reported_with_a_hint() {
        let err = bitmap_to_text(
            Path::new("movie.mkv"),
            5,
            Path::new("/nonexistent/rustitles"),
        )
        .unwrap_err();
        let message = err.to_string();
        assert!(message.contains("--rustitles"), "{message}");
    }
}
