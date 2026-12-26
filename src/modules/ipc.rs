//! IPC line protocol between the client mode and the running daemon.
//! One command per line, one reply line back. Effect names are validated
//! through Blood ids at parse time boundaries (random stays symbolic here).

use crate::modules::blood_ffi;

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
}

pub fn parse_command(line: &str) -> Result<Command, String> {
    let mut parts = line.split_whitespace();
    let verb = parts.next().ok_or("empty command")?;
    match verb {
        "set" => {
            let path = parts.next().ok_or("set requires an image path")?.to_string();
            let effect = parts.next().map(|s| s.to_string());
            if let Some(e) = &effect {
                if e != "random" && blood_ffi::effect_id_from_name(e).is_none() {
                    return Err(format!("unknown effect: {e}"));
                }
            }
            Ok(Command::Set { path, effect })
        }
        "next" => Ok(Command::Next),
        "prev" => Ok(Command::Prev),
        "list-effects" => Ok(Command::ListEffects),
        "status" => Ok(Command::Status),
        "pause" => Ok(Command::Pause { reason: parts.next().unwrap_or("user").to_string() }),
        "resume" => Ok(Command::Resume { reason: parts.next().unwrap_or("user").to_string() }),
        "duration" => {
            let raw = parts.next().ok_or("duration requires milliseconds")?;
            let ms: u64 = raw.parse().map_err(|_| format!("invalid duration: {raw}"))?;
            if ms == 0 { return Err("duration must be > 0".into()); }
            Ok(Command::Duration { ms })
        }
        _ => Err(format!("unknown command: {verb}")),
    }
}

pub fn effect_names() -> Vec<&'static str> {
    vec!["fade", "wipe", "disc", "grow", "stripes", "wave", "honeycomb"]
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
        assert_eq!(effect_names().len(), blood_ffi::effect_count() as usize);
    }

    #[test]
    fn rejects_bad_input() {
        assert!(parse_command("").is_err());
        assert!(parse_command("set").is_err());
        assert!(parse_command("set /tmp/a.png zoom").is_err());
        assert!(parse_command("duration 0").is_err());
        assert!(parse_command("duration soon").is_err());
        assert!(parse_command("explode").is_err());
    }
}
