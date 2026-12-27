//! The program as an editor starts it.

use std::process::{Command, Stdio};

/// Editors append `login` to `touchdown acp`. That must sign in, not wait as a server.
#[test]
fn an_editor_can_sign_in() {
    let home = std::env::temp_dir().join(format!("td-editor-{}", std::process::id()));
    let out = |args: &[&str]| {
        let o = Command::new(env!("CARGO_BIN_EXE_touchdown"))
            .args(args)
            .env("TOUCHDOWN_HOME", &home)
            .stdin(Stdio::null())
            .output()
            .unwrap();
        (o.status.success(), String::from_utf8_lossy(&o.stderr).to_string())
    };
    // Nothing listens on port 1, so signing in fails, and says so.
    let (good, said) = out(&["acp", "login", "ollama", "--url", "http://127.0.0.1:1/v1"]);
    assert!(!good && said.contains("Nothing answers"), "{said}");
    // Without `login` it is still the server, which ends when the editor goes away.
    assert!(out(&["acp"]).0);
    let _ = std::fs::remove_dir_all(&home);
}

/// A file name can hold codes that change what the terminal shows.
#[test]
fn undo_prints_plain_file_names() {
    use touchdown_core::{Home, checkpoint::Checkpoints, trust::fingerprint_text};
    let dir = std::env::temp_dir().join(format!("td-undo-{}", std::process::id()));
    std::fs::create_dir_all(dir.join("app")).unwrap();
    let (root, home) = (dir.join("app").canonicalize().unwrap(), Home(dir.join("home")));
    assert!(Command::new("git").args(["init", "-q"]).current_dir(&root).status().unwrap().success());
    std::fs::write(root.join("Cargo.toml"), "").unwrap();
    let c = Checkpoints::open(&root, &home.path("undo").join(fingerprint_text(&root.to_string_lossy())));
    let c = c.unwrap();
    let before = c.save().unwrap();
    std::fs::write(root.join("a\u{1b}[8mb.txt"), "x").unwrap();
    c.finish(&before, "1", "work").unwrap();
    let o = Command::new(env!("CARGO_BIN_EXE_touchdown"))
        .arg("undo")
        .current_dir(&root)
        .env("TOUCHDOWN_HOME", &home.0)
        .stdin(Stdio::null())
        .output()
        .unwrap();
    let said = String::from_utf8_lossy(&o.stdout);
    assert!(said.contains("Undid \"work\"") && !said.contains('\u{1b}'), "{said:?} {:?}", o.stderr);
    std::fs::remove_dir_all(&dir).unwrap();
}

/// A tag can be moved to other code. The release may use only the exact code that was looked at.
#[test]
fn workflows_use_exact_versions_of_actions() {
    let dir = concat!(env!("CARGO_MANIFEST_DIR"), "/../../.github/workflows");
    let mut seen = 0;
    for e in std::fs::read_dir(dir).unwrap().flatten() {
        let text = std::fs::read_to_string(e.path()).unwrap();
        for used in text.lines().filter_map(|l| l.split_once("uses: ")).map(|x| x.1) {
            let version = used.split_once('@').map(|x| x.1.split(' ').next().unwrap());
            let exact = version.is_some_and(|v| v.len() == 40 && v.chars().all(|c| c.is_ascii_hexdigit()));
            assert!(exact || used.starts_with("./"), "{used}");
            seen += 1;
        }
    }
    assert!(seen > 10);
}
