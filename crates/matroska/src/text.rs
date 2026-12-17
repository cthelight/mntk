//! Subtitle text cleanup: turns raw subtitle frame payloads into plain
//! text for the episode matcher.

/// Cleans one subtitle frame payload into plain text.
///
/// `codec_id` decides the cleanup: ASS/SSA payloads keep only their
/// `Dialogue:` lines (markup stripped), everything else is treated as
/// SRT-style text with inline tags removed.
pub fn clean_frame(codec_id: &str, bytes: &[u8]) -> String {
    let raw = String::from_utf8_lossy(bytes);
    // Some muxers NUL-pad codec payloads.
    let raw = raw.trim_end_matches('\0');
    if is_ass(codec_id) {
        clean_ass(raw)
    } else {
        clean_srt(raw)
    }
}

fn is_ass(codec_id: &str) -> bool {
    codec_id.eq_ignore_ascii_case("S_TEXT/ASS") || codec_id.eq_ignore_ascii_case("S_TEXT/SSA")
}

/// Cleans an ASS/SSA payload.
///
/// Keeps only `Dialogue:` lines, strips their nine header fields, removes
/// override blocks (`{\...}`), expands `\N` line breaks, and turns `\h`
/// hard spaces into spaces.
fn clean_ass(raw: &str) -> String {
    let normalized = raw.replace("\r\n", "\n");
    let mut out = String::new();
    for line in normalized.lines() {
        let Some(text) = strip_dialogue_prefix(line.trim_start()) else {
            // Format:, Style:, Script Info: and friends carry no dialogue.
            continue;
        };
        // Expand ASS line breaks *within* the dialogue text; a `\N` must
        // not split the line before the prefix is stripped.
        let text = text.replace("\\N", "\n").replace("\\n", "\n");
        let cleaned = strip_overrides(&text).trim().to_string();
        if cleaned.is_empty() {
            continue;
        }
        if !out.is_empty() {
            out.push('\n');
        }
        out.push_str(&cleaned);
    }
    out
}

/// If `line` is an ASS `Dialogue:` line, returns everything after the
/// ninth comma (the spoken text); otherwise `None`.
fn strip_dialogue_prefix(line: &str) -> Option<&str> {
    const PREFIX: &str = "Dialogue:";
    if line.len() < PREFIX.len() || !line[..PREFIX.len()].eq_ignore_ascii_case(PREFIX) {
        return None;
    }
    let mut rest = &line[PREFIX.len()..];
    // Layer,Start,End,Style,Name,MarginL,MarginR,MarginV,Effect — then Text.
    for _ in 0..9 {
        rest = rest.split_once(',')?.1;
    }
    Some(rest)
}

/// Removes ASS override blocks and inline control codes from dialogue text.
fn strip_overrides(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut chars = text.chars().peekable();
    while let Some(character) = chars.next() {
        match character {
            '{' => {
                // Override block: skip to the closing brace, honouring
                // `\}` escapes.
                while let Some(character) = chars.next() {
                    match character {
                        '\\' => {
                            chars.next();
                        }
                        '}' => break,
                        _ => {}
                    }
                }
            }
            '\\' => match chars.peek() {
                // `\h` is a hard space; other control codes are dropped.
                Some('h') | Some('H') => {
                    out.push(' ');
                    chars.next();
                }
                _ => {
                    chars.next();
                }
            },
            _ => out.push(character),
        }
    }
    out
}

/// Cleans an SRT-style payload: removes inline tags (`<i>`, `<font ...>`)
/// and normalises line breaks.
fn clean_srt(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    let mut chars = raw.chars().peekable();
    while let Some(character) = chars.next() {
        match character {
            '<' => {
                for character in chars.by_ref() {
                    if character == '>' {
                        break;
                    }
                }
            }
            '\r' => {
                // CRLF becomes a plain line break.
                if chars.peek() == Some(&'\n') {
                    chars.next();
                }
                out.push('\n');
            }
            _ => out.push(character),
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ass_keeps_dialogue_and_strips_markup() {
        let payload =
            "Dialogue: 0,0:00:01.00,0:00:04.00,Default,,0,0,0,,{\\i1}Hi{\\i0\\b1} there\\hthere";
        assert_eq!(
            clean_frame("S_TEXT/ASS", payload.as_bytes()),
            "Hi there there"
        );
    }

    #[test]
    fn ass_expands_line_breaks_and_keeps_them() {
        let payload = "Dialogue: 0,0:00:00.00,0:00:02.00,Default,,0,0,0,,first\\Nsecond";
        assert_eq!(
            clean_frame("S_TEXT/ASS", payload.as_bytes()),
            "first\nsecond"
        );
    }

    #[test]
    fn ass_drops_non_dialogue_lines() {
        let payload = "Format: Layer, Start, End\nStyle: Default,Arial,16\nDialogue: 0,0:00:00.00,0:00:01.00,Default,,0,0,0,,kept";
        assert_eq!(clean_frame("S_TEXT/ASS", payload.as_bytes()), "kept");
    }

    #[test]
    fn ass_handles_escaped_braces_in_overrides() {
        // The override block ends at the *unescaped* brace.
        let payload = "Dialogue: 0,0:00:00.00,0:00:01.00,Default,,0,0,0,,{\\fn \\{\\faxtra}after";
        assert_eq!(clean_frame("S_TEXT/ASS", payload.as_bytes()), "after");
    }

    #[test]
    fn ass_dialogue_prefix_is_case_insensitive() {
        let payload = "dialogue: 0,0:00:00.00,0:00:01.00,Default,,0,0,0,,case";
        assert_eq!(clean_frame("S_TEXT/ASS", payload.as_bytes()), "case");
    }

    #[test]
    fn srt_strips_inline_tags() {
        let payload = "<i>italic</i> and <font color=\"red\">red</font> text";
        assert_eq!(
            clean_frame("S_TEXT/UTF8", payload.as_bytes()),
            "italic and red text"
        );
    }

    #[test]
    fn srt_keeps_multiline_structure() {
        let payload = "line one\r\nline two";
        assert_eq!(
            clean_frame("S_TEXT/UTF8", payload.as_bytes()),
            "line one\nline two"
        );
    }

    #[test]
    fn nul_padding_is_stripped() {
        let payload = b"padded\0\0";
        assert_eq!(clean_frame("S_TEXT/UTF8", payload), "padded");
    }

    #[test]
    fn unknown_text_codecs_fall_back_to_srt_cleanup() {
        let payload = "<u>under</u>";
        assert_eq!(clean_frame("S_TEXT/WEBVTT", payload.as_bytes()), "under");
    }

    #[test]
    fn invalid_utf8_is_replaced_not_rejected() {
        let payload = [b'o', b'k', 0xFF];
        assert_eq!(clean_frame("S_TEXT/UTF8", &payload), "ok\u{FFFD}");
    }
}
