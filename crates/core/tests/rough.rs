//! What happens when things are not as they should be: damaged files, stops in the middle, odd bytes.

mod common;
use common::*;
use serde_json::json;
use std::fs;
use std::io::Write;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use touchdown_core::{Outcome, session::Session};
use touchdown_models::fake::Answer as Reply;
use touchdown_models::{Cancel, Message};

fn result(files: &[(&str, &str)], prepare: impl Fn(&Bed), tool: &str, args: serde_json::Value) -> String {
    let b = Bed::script(files, vec![Reply::call(tool, args)]);
    prepare(&b);
    b.agent().turn("go").unwrap();
    b.tool_results().remove(0)
}

#[test]
fn a_session_cut_off_inside_a_letter_goes_on() {
    let b = Bed::script(&[("a.txt", "x")], vec![Reply::text("hello"), Reply::text("again")]);
    let mut a = b.agent();
    a.turn("first").unwrap();
    let id = a.session_id().to_string();
    drop(a);
    let brain = b.project.join(".brain");
    let file = brain.join(format!("sessions/{id}.jsonl"));
    // The disk was full, or the power went, in the middle of "é".
    let mut f = fs::OpenOptions::new().append(true).open(&file).unwrap();
    f.write_all(b"{\"type\":\"message\",\"message\":{\"role\":\"user\",\"text\":\"caf\xc3").unwrap();
    assert_eq!(Session::list(&brain)[0].title, "first");
    let mut a = b.agent_with(|o| o.resume = Some(id.clone()));
    assert_eq!(a.history().len(), 2, "everything before the damage is there");
    a.turn("second").unwrap();
    // What is said next must not be glued to the half line, or it would be lost too.
    let asked: Vec<String> = Session::points(&brain, &id).into_iter().map(|p| p.text).collect();
    assert_eq!(asked, ["first", "second"]);
    assert_eq!(Session::asked(&brain), ["first", "second"]);
    assert_eq!(Session::read(&brain, &id).unwrap().1.len(), 4);
}

#[test]
fn stopping_in_the_middle_leaves_a_conversation_that_goes_on() {
    let cancel: Arc<Mutex<Cancel>> = Default::default();
    let (stop, mut n) = (cancel.clone(), 0);
    let b = Bed::new(&[("a.txt", "x")], move |_| {
        n += 1;
        match n {
            1 => {
                let c = stop.lock().unwrap().clone();
                std::thread::spawn(move || {
                    std::thread::sleep(Duration::from_millis(700));
                    c.stop();
                });
                Reply::Calls(
                    "Two things.".into(),
                    vec![
                        ("shell".into(), json!({"command": "echo began; sleep 30"})),
                        ("write_file".into(), json!({"path": "b.txt", "content": "never"})),
                    ],
                )
            }
            _ => Reply::text("fine"),
        }
    });
    let mut a = b.agent();
    *cancel.lock().unwrap() = a.tools.cancel.clone();
    assert_eq!(a.turn("work").unwrap(), Outcome::Stopped);
    assert!(!b.project.join("b.txt").exists(), "nothing starts after a stop");
    let id = a.session_id().to_string();
    drop(a);
    let mut a = b.agent_with(|o| o.resume = Some(id));
    a.turn("go on").unwrap();
    // Every call needs exactly one result, or the provider refuses the conversation.
    let chats = b.chats();
    let m = chats.last().unwrap()["messages"].as_array().unwrap();
    let ids: Vec<_> = m.iter().filter(|m| m["role"] == "tool").map(|m| m["tool_call_id"].clone()).collect();
    assert_eq!(ids, ["c0", "c1"]);
    assert!(matches!(a.history().last(), Some(Message::Assistant { text, .. }) if text == "fine"));
}

#[test]
fn stopping_while_the_model_writes_keeps_the_request() {
    let slow = Arc::new(AtomicBool::new(true));
    let wait = slow.clone();
    let b = Bed::new(&[("a.txt", "x")], move |_| {
        if wait.swap(false, Ordering::SeqCst) {
            std::thread::sleep(Duration::from_secs(3));
        }
        Reply::text("fine")
    });
    let mut a = b.agent();
    let c = a.tools.cancel.clone();
    let stop = c.clone();
    std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(200));
        stop.stop();
    });
    assert_eq!(a.turn("the request").unwrap(), Outcome::Stopped);
    c.reset();
    a.go_on().unwrap();
    assert!(b.chats().last().unwrap()["messages"].to_string().contains("the request"));
}

#[test]
fn a_line_that_is_too_long_says_so() {
    let long = format!("first\n{}\nlast\n", "é".repeat(5000));
    let text = result(&[("a.min.js", &long)], |_| {}, "read_file", json!({"path": "a.min.js"}));
    assert!(text.contains("1\tfirst\n") && text.contains("3\tlast\n"), "{text}");
    let line = text.lines().nth(1).unwrap();
    assert!(line.len() < 2100 && line.ends_with("(line cut, 5000 characters in all)"), "{line}");
}

#[test]
fn a_search_names_the_files_it_left_out() {
    let prepare = |b: &Bed| {
        fs::write(b.project.join("big.sql"), "insert needle;\n".repeat(200_000)).unwrap();
        fs::write(b.project.join("film.mp4"), vec![0u8; 3 << 20]).unwrap();
    };
    let text = result(&[("a.txt", "nothing")], prepare, "search", json!({"pattern": "needle"}));
    assert!(text.starts_with("No matches.") && text.contains("big.sql"), "{text}");
    assert!(!text.contains("film.mp4"), "nobody looks for words in a film: {text}");
}

#[test]
fn a_search_copes_with_odd_files() {
    let prepare = |b: &Bed| {
        fs::write(b.project.join("latin.txt"), b"caf\xe9 needle\n").unwrap();
        fs::write(b.project.join("windows.txt"), "one\r\nneedle\r\n").unwrap();
        fs::write(b.project.join("data.bin"), b"needle\0needle").unwrap();
        fs::write(b.project.join(".env"), "needle=1\n").unwrap();
        fs::write(b.project.join("long.txt"), "x".repeat(10_000) + "needle").unwrap();
    };
    let text = result(&[("a.txt", "")], prepare, "search", json!({"pattern": "needle$"}));
    let mut lines: Vec<&str> = text.lines().collect();
    lines.sort();
    let long = format!("long.txt:1: {}", "x".repeat(300));
    assert_eq!(lines, ["latin.txt:1: caf\u{fffd} needle", &long, "windows.txt:2: needle"]);
}

#[test]
fn a_search_with_very_many_matches_stays_short_and_counts_all() {
    let prepare = |b: &Bed| {
        for i in 0..900 {
            fs::write(b.project.join(format!("f{i}.txt")), "needle\n".repeat(50)).unwrap();
        }
    };
    let search = || {
        let b = Bed::script(&[], vec![Reply::call("search", json!({"pattern": "needle"})); 3]);
        prepare(&b);
        b.agent().turn("go").unwrap();
        b.tool_results()
    };
    let all = search();
    assert!(all[0].contains("(45000 matches in total;"), "{}", all[0]);
    // The first 200 count, and at most 40 of them from one file are shown. The same each time.
    assert_eq!(all[0].lines().filter(|l| l.contains(": needle")).count(), 160);
    let first = all[0].split(':').next().unwrap();
    assert_eq!(all[0].matches(&format!("{first}:")).count(), 40);
    assert!(all[0] == all[1] && all[1] == all[2]);
}
