//! Conversations on disk: one `.jsonl` file each, only ever added to.

use crate::Result;
use crate::agent::WENT_ON;
use serde::{Deserialize, Serialize};
use std::collections::HashSet;
use std::fs::{self, File, OpenOptions};
use std::io::{BufRead, BufReader, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};
use touchdown_models::Message;

#[derive(Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "lowercase")]
enum Line {
    Start {
        time: u64,
        system: String,
    },
    Message {
        message: Message,
    },
    /// The user's next request begins here.
    Turn {
        id: String,
        text: String,
    },
    /// The conversation was shortened; it now starts with these.
    Reset {
        messages: Vec<Message>,
    },
    /// Everything since the start of this turn is forgotten.
    Rewind {
        id: String,
    },
}

pub struct Session {
    pub id: String,
    file: Option<File>,
}

/// The start of one of the user's requests.
#[derive(Clone, Debug, PartialEq)]
pub struct Point {
    pub id: String,
    pub text: String,
}

/// A conversation as it stands after everything in its file.
struct Replay {
    system: String,
    messages: Vec<Message>,
    points: Vec<Point>,
}

impl Replay {
    fn read(text: &str) -> Replay {
        let lines: Vec<Line> = text.lines().filter_map(|l| serde_json::from_str(l).ok()).collect();
        Self::of(&lines)
    }

    fn of(lines: &[Line]) -> Replay {
        // Going back means leaving out what was said after the turn began, so find the last such
        // line first: everything before it is replayed up to that turn.
        let back = lines.iter().rposition(|l| matches!(l, Line::Rewind { .. }));
        let (mut r, rest) = match back {
            Some(at) => {
                let Line::Rewind { id } = &lines[at] else { unreachable!() };
                let start =
                    lines[..at].iter().rposition(|l| matches!(l, Line::Turn { id: i, .. } if i == id));
                (Self::of(&lines[..start.unwrap_or(at)]), &lines[at + 1..])
            }
            None => (Replay { system: String::new(), messages: vec![], points: vec![] }, lines),
        };
        for l in rest {
            match l {
                Line::Start { system, .. } => r.system = system.clone(),
                Line::Message { message } => r.messages.push(message.clone()),
                Line::Turn { id, text } => r.points.push(Point { id: id.clone(), text: text.clone() }),
                Line::Reset { messages } => r.messages = messages.clone(),
                Line::Rewind { .. } => {}
            }
        }
        r
    }
}

pub struct Saved {
    pub id: String,
    pub time: u64,
    pub title: String,
}

pub fn now() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_secs())
}

fn path(brain: &Path, id: &str) -> PathBuf {
    brain.join("sessions").join(format!("{id}.jsonl"))
}

/// The whole file. The last line can be cut off anywhere, also inside a letter.
fn text(brain: &Path, id: &str) -> std::io::Result<String> {
    fs::read(path(brain, id)).map(|b| String::from_utf8_lossy(&b).into_owned())
}

impl Session {
    pub fn create(brain: &Path, system: &str) -> Result<Session> {
        let dir = brain.join("sessions");
        // Conversations can quote private files, and a project folder may be open to others.
        crate::config::private_folder(&dir)
            .map_err(|e| format!("could not create {}: {e}", dir.display()))?;
        let (time, mut n) = (now(), 0);
        let (id, file) = loop {
            let id = format!(
                "{time}-{}{}",
                std::process::id(),
                if n == 0 { String::new() } else { format!("-{n}") }
            );
            let mut new = OpenOptions::new();
            // A conversation can hold pictures of the user's screen.
            #[cfg(unix)]
            std::os::unix::fs::OpenOptionsExt::mode(&mut new, 0o600);
            match new.append(true).create_new(true).open(path(brain, &id)) {
                Ok(f) => break (id, f),
                Err(_) if n < 100 => n += 1,
                Err(e) => return Err(format!("could not save the session: {e}")),
            }
        };
        let mut s = Session { id, file: Some(file) };
        s.write(&Line::Start { time, system: system.into() });
        Ok(s)
    }

    pub fn unsaved() -> Session {
        Session { id: String::new(), file: None }
    }

    fn write(&mut self, line: &Line) {
        if let (Some(f), Ok(mut text)) = (&mut self.file, serde_json::to_string(line)) {
            text.push('\n');
            let _ = f.write_all(text.as_bytes());
        }
    }

    pub fn add(&mut self, m: &Message) {
        self.write(&Line::Message { message: m.clone() });
    }

    /// Marks where a request begins and returns its id.
    pub fn turn(&mut self, text: &str) -> String {
        use std::sync::atomic::{AtomicU64, Ordering};
        static N: AtomicU64 = AtomicU64::new(0);
        let nanos = SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_nanos());
        let id = format!("{nanos}-{}-{}", std::process::id(), N.fetch_add(1, Ordering::Relaxed));
        self.write(&Line::Turn { id: id.clone(), text: text.into() });
        id
    }

    /// Forgets everything since that turn began. Returns what is left.
    pub fn rewind(&mut self, brain: &Path, id: &str) -> Result<Vec<Message>> {
        if !Self::points(brain, &self.id).iter().any(|p| p.id == id) {
            return Err("That message is not part of this conversation any more.".into());
        }
        self.write(&Line::Rewind { id: id.into() });
        Ok(Self::read(brain, &self.id)?.1)
    }

    /// The user's requests in a saved conversation, oldest first.
    pub fn points(brain: &Path, id: &str) -> Vec<Point> {
        text(brain, id).map(|t| Replay::read(&t).points).unwrap_or_default()
    }

    /// What the user asked for in this project, in any conversation: the oldest first, each text once.
    pub fn asked(brain: &Path) -> Vec<String> {
        const MOST: usize = 500;
        let mut files: Vec<(u64, PathBuf)> = fs::read_dir(brain.join("sessions"))
            .into_iter()
            .flatten()
            .flatten()
            .filter_map(|e| {
                let id = e.file_name().to_str()?.strip_suffix(".jsonl")?.to_string();
                Some((id.split('-').next()?.parse().ok()?, e.path()))
            })
            .collect();
        files.sort_by(|a, b| b.cmp(a));
        // Collected from the newest to the oldest, so that a repeated text keeps its latest place.
        let (mut out, mut seen) = (vec![], HashSet::new());
        for (_, path) in files {
            let Ok(f) = File::open(path) else { continue };
            let turns: Vec<String> = BufReader::new(f)
                .split(b'\n')
                .map_while(|l| l.ok())
                // Most of a file is what tools said; that need not be understood.
                .filter(|l| l.starts_with(br#"{"type":"turn""#))
                .filter_map(|l| match serde_json::from_slice(&l).ok()? {
                    Line::Turn { text, .. } if text != WENT_ON => Some(text),
                    _ => None,
                })
                .collect();
            out.extend(turns.into_iter().rev().filter(|t| seen.insert(t.clone())));
            if out.len() >= MOST {
                out.truncate(MOST);
                break;
            }
        }
        out.reverse();
        out
    }

    /// The system prompt and messages of a saved conversation.
    pub fn read(brain: &Path, id: &str) -> Result<(String, Vec<Message>)> {
        if id.is_empty() || !id.chars().all(|c| c.is_ascii_digit() || c == '-') {
            return Err(format!("`{id}` is not a session id"));
        }
        let text = text(brain, id).map_err(|_| format!("there is no session `{id}` here"))?;
        let mut r = Replay::read(&text);
        close_open_calls(&mut r.messages);
        Ok((r.system, r.messages))
    }

    pub fn reset(&mut self, messages: &[Message]) {
        self.write(&Line::Reset { messages: messages.to_vec() });
    }

    /// Opens a saved session. Returns its original system prompt, so cached prompts stay valid.
    pub fn open(brain: &Path, id: &str) -> Result<(Session, String, Vec<Message>)> {
        let (system, messages) = Self::read(brain, id)?;
        let at = path(brain, id);
        let mut file = OpenOptions::new().read(true).append(true).open(at).map_err(|e| e.to_string())?;
        // Ends a line that was cut off. The next one would be lost together with it.
        let mut last = *b"\n";
        if file.seek(SeekFrom::End(-1)).is_ok() && file.read_exact(&mut last).is_ok() && last != *b"\n" {
            file.write_all(b"\n").map_err(|e| e.to_string())?;
        }
        // An older version may have left them open to other people on this computer.
        let _ = crate::config::private_folder(&brain.join("sessions"));
        #[cfg(unix)]
        let _ = file.set_permissions(std::os::unix::fs::PermissionsExt::from_mode(0o600));
        Ok((Session { id: id.into(), file: Some(file) }, system, messages))
    }

    /// Newest first.
    pub fn list(brain: &Path) -> Vec<Saved> {
        let mut out: Vec<Saved> = fs::read_dir(brain.join("sessions"))
            .into_iter()
            .flatten()
            .flatten()
            .filter_map(|e| {
                let id = e.file_name().to_str()?.strip_suffix(".jsonl")?.to_string();
                // The first lines are enough. All conversations together can be hundreds of megabytes.
                let lines = BufReader::new(File::open(e.path()).ok()?).split(b'\n').take(6).flatten();
                let title = lines.into_iter().find_map(|l| match serde_json::from_slice(&l).ok()? {
                    Line::Message { message: Message::User { text, .. } } => {
                        Some(crate::text::one_line(&text, 70))
                    }
                    _ => None,
                })?;
                Some(Saved { time: id.split('-').next()?.parse().ok()?, id, title })
            })
            .collect();
        out.sort_by(|a, b| b.time.cmp(&a.time).then(b.id.cmp(&a.id)));
        out
    }
}

/// A session that stopped mid-tool has calls without results, which every API rejects.
pub fn close_open_calls(messages: &mut Vec<Message>) {
    let Some(at) = messages.iter().rposition(|m| matches!(m, Message::Assistant { .. })) else { return };
    let Message::Assistant { calls, .. } = &messages[at] else { return };
    let missing: Vec<Message> = calls
        .iter()
        .filter(|c| !messages[at..].iter().any(|m| matches!(m, Message::Tool { id, .. } if *id == c.id)))
        .map(|c| Message::Tool {
            id: c.id.clone(),
            name: c.name.clone(),
            text: "Stopped before it finished.".into(),
        })
        .collect();
    let end = messages[at + 1..].iter().take_while(|m| matches!(m, Message::Tool { .. })).count();
    messages.splice(at + 1 + end..at + 1 + end, missing);
}
