//! IPC line protocol between the client mode and the running daemon.
//! One command per line, one reply line back. Effect names are validated
//! through Blood ids at parse time boundaries (random stays symbolic here).

use crate::modules::blood_ffi;

/// awww v0.12.1 transition aliases (client/src/imgproc.rs:634-671):
/// wipes with fixed angles and grow/outer shorthands.
pub const EFFECT_ALIASES: [&str; 6] = ["left", "right", "top", "bottom", "center", "any"];

#[derive(Debug, PartialEq)]
pub enum Command {
    Set { path: String, effect: Option<String> },
    Next,
    Prev,
    ListEffects,
    Status,
    Pause { reason: String },
    Resume { reason: String },
    Duration { ms: u64 },
    Fps { fps: u32 },
}

pub const MIN_FPS: u32 = 1;
pub const MAX_FPS: u32 = 240;

/// Split a command line honoring double-quoted segments (with backslash
/// escapes inside quotes), so paths containing spaces survive as one token.
pub fn split_line(line: &str) -> Vec<String> {
    let mut parts = Vec::new();
    let mut cur = String::new();
    let mut chars = line.chars().peekable();
    let mut in_quotes = false;
    let mut has_token = false;
    while let Some(c) = chars.next() {
        match c {
            '"' => { in_quotes = !in_quotes; has_token = true; }
            '\\' if in_quotes => {
                if let Some(n) = chars.next() { cur.push(n); }
                has_token = true;
            }
            c if c.is_whitespace() && !in_quotes => {
                if has_token { parts.push(std::mem::take(&mut cur)); has_token = false; }
            }
            _ => { cur.push(c); has_token = true; }
        }
    }
    if has_token { parts.push(cur); }
    parts
}

/// Inverse of split_line: quote any part that needs it. The client sends
/// argv joined through here so paths with spaces stay one token.
pub fn join_line(parts: &[String]) -> String {
    parts.iter().map(|p| {
        if p.is_empty() || p.chars().any(|c| c.is_whitespace() || c == '"' || c == '\\') {
            format!("\"{}\"", p.replace('\\', "\\\\").replace('"', "\\\""))
        } else {
            p.clone()
        }
    }).collect::<Vec<_>>().join(" ")
}

#[allow(dead_code)]
pub fn parse_command(line: &str) -> Result<Command, String> {
    parse_command_inner(line, |e| blood_ffi::effect_id_from_name(e).is_some())
}

/// Parse an IPC command validating effect names against a caller-supplied
/// table (computed on the main thread from Blood) so background IPC threads
/// never invoke the Blood FFI runtime directly.
pub fn parse_command_with_effects(line: &str, valid_effects: &[&str]) -> Result<Command, String> {
    parse_command_inner(line, |e| valid_effects.contains(&e))
}

fn parse_command_inner(line: &str, is_blood_effect: impl Fn(&str) -> bool) -> Result<Command, String> {
    let mut parts = split_line(line).into_iter();
    let verb = parts.next().ok_or("empty command")?;
    match verb.as_str() {
        "set" => {
            let path = parts.next().ok_or("set requires an image path")?.to_string();
            let effect = parts.next().map(|s| s.to_string());
            if let Some(e) = &effect {
                let known = e == "random"
                    || EFFECT_ALIASES.contains(&e.as_str())
                    || is_blood_effect(e);
                if !known {
                    return Err(format!("unknown effect: {e}"));
                }
            }
            Ok(Command::Set { path, effect })
        }
        "next" => Ok(Command::Next),
        "prev" => Ok(Command::Prev),
        "list-effects" => Ok(Command::ListEffects),
        "status" => Ok(Command::Status),
        "pause" => Ok(Command::Pause { reason: parts.next().unwrap_or_else(|| "user".to_string()) }),
        "resume" => Ok(Command::Resume { reason: parts.next().unwrap_or_else(|| "user".to_string()) }),
        "duration" => {
            let raw = parts.next().ok_or("duration requires milliseconds")?;
            let ms: u64 = raw.parse().map_err(|_| format!("invalid duration: {raw}"))?;
            if ms == 0 { return Err("duration must be > 0".into()); }
            Ok(Command::Duration { ms })
        }
        "fps" => {
            let raw = parts.next().ok_or("fps requires a value")?;
            let fps: u32 = raw.parse().map_err(|_| format!("invalid fps: {raw}"))?;
            if !(MIN_FPS..=MAX_FPS).contains(&fps) {
                return Err(format!("fps must be between {MIN_FPS} and {MAX_FPS}"));
            }
            Ok(Command::Fps { fps })
        }
        _ => Err(format!("unknown command: {verb}")),
    }
}

pub fn effect_names() -> Vec<&'static str> {
    vec!["fade", "wipe", "disc", "grow", "stripes", "wave", "honeycomb", "none", "simple", "outer"]
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_all_verbs() {
        assert_eq!(
            parse_command("set /tmp/a.png fade").unwrap(),
            Command::Set { path: "/tmp/a.png".into(), effect: Some("fade".into()) }
        );
        assert_eq!(parse_command("next").unwrap(), Command::Next);
        assert_eq!(parse_command("prev").unwrap(), Command::Prev);
        assert_eq!(parse_command("list-effects").unwrap(), Command::ListEffects);
        assert_eq!(parse_command("status").unwrap(), Command::Status);
        assert_eq!(parse_command("pause lock").unwrap(), Command::Pause { reason: "lock".into() });
        assert_eq!(parse_command("resume lock").unwrap(), Command::Resume { reason: "lock".into() });
        assert_eq!(parse_command("duration 1500").unwrap(), Command::Duration { ms: 1500 });
        assert_eq!(parse_command("fps 30").unwrap(), Command::Fps { fps: 30 });
        assert_eq!(parse_command("fps 240").unwrap(), Command::Fps { fps: 240 });
        assert_eq!(parse_command("fps 1").unwrap(), Command::Fps { fps: 1 });
        assert_eq!(effect_names().len(), blood_ffi::effect_count() as usize);
        assert_eq!(effect_names().len(), 10);
        assert!(effect_names().contains(&"none"));
        assert!(effect_names().contains(&"simple"));
        assert!(effect_names().contains(&"outer"));
        let mut listed = effect_names();
        listed.push("random");
        assert_eq!(listed.len(), 11);
    }

    #[test]
    fn parses_awww_aliases_as_set_effects() {
        for alias in ["left", "right", "top", "bottom", "center", "any", "random"] {
            let line = format!("set /tmp/a.png {alias}");
            assert_eq!(
                parse_command(&line).unwrap(),
                Command::Set { path: "/tmp/a.png".into(), effect: Some(alias.into()) }
            );
        }
    }

    #[test]
    fn parses_quoted_paths_with_spaces() {
        assert_eq!(
            parse_command("set \"/tmp/rikka sleeping.mp4\" fade").unwrap(),
            Command::Set { path: "/tmp/rikka sleeping.mp4".into(), effect: Some("fade".into()) }
        );
        let line = join_line(&["set".into(), "/tmp/rikka sleeping.mp4".into(), "fade".into()]);
        assert_eq!(
            parse_command(&line).unwrap(),
            Command::Set { path: "/tmp/rikka sleeping.mp4".into(), effect: Some("fade".into()) }
        );
    }

    #[test]
    fn rejects_bad_input() {
        assert!(parse_command("").is_err());
        assert!(parse_command("set").is_err());
        assert!(parse_command("set /tmp/a.png zoom").is_err());
        assert!(parse_command("duration 0").is_err());
        assert!(parse_command("duration soon").is_err());
        assert!(parse_command("fps").is_err());
        assert!(parse_command("fps 0").is_err());
        assert!(parse_command("fps 241").is_err());
        assert!(parse_command("fps fast").is_err());
        assert!(parse_command("explode").is_err());
    }
}
