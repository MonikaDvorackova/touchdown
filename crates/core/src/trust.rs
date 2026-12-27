//! Remembers which projects may start their own programs and add skills.
//! The answer is tied to the exact contents, so a later change asks again.

use crate::config::Home;
use crate::safety::tidy;
use crate::{Result, hooks, mcp, skills};
use std::collections::BTreeMap;
use std::fs;
use std::hash::Hasher;
use std::path::{Path, PathBuf};

/// Stable content hash of files and folders.
pub fn fingerprint(paths: &[&Path]) -> String {
    #[allow(deprecated)]
    let mut hashers = [std::hash::SipHasher::new_with_keys(1, 2), std::hash::SipHasher::new_with_keys(3, 4)];
    fn add(p: &Path, base: &Path, put: &mut dyn FnMut(&[u8])) {
        put(p.strip_prefix(base).unwrap_or(p).to_string_lossy().as_bytes());
        if p.is_dir() {
            let mut list: Vec<_> =
                fs::read_dir(p).into_iter().flatten().flatten().map(|e| e.path()).collect();
            list.sort();
            for e in list.iter().filter(|e| !e.ends_with(".git") && !e.ends_with("__pycache__")) {
                add(e, base, put);
            }
        } else if let Some(b) = p.is_file().then(|| fs::read(p).ok()).flatten() {
            put(&(b.len() as u64).to_le_bytes());
            put(&b);
        }
    }
    for p in paths.iter().filter(|p| p.exists()) {
        add(p, p, &mut |b| hashers.iter_mut().for_each(|h| h.write(b)));
    }
    hashers.iter().map(|h| format!("{:016x}", h.finish())).collect()
}

/// The same for files that each have a role: text that moves from one file to another counts as a change.
fn fingerprint_named(files: &BTreeMap<String, PathBuf>) -> String {
    #[allow(deprecated)]
    let mut hashers = [std::hash::SipHasher::new_with_keys(1, 2), std::hash::SipHasher::new_with_keys(3, 4)];
    for (name, p) in files.iter().filter(|(_, p)| p.exists()) {
        let part = format!("{}:{name}{}", name.len(), fingerprint(&[p]));
        hashers.iter_mut().for_each(|h| h.write(part.as_bytes()));
    }
    hashers.iter().map(|h| format!("{:016x}", h.finish())).collect()
}

/// What programs run when they are given a folder.
const ENTRIES: &[&str] = &[
    "package.json",
    "index.js",
    "index.mjs",
    "index.cjs",
    "index.ts",
    "__main__.py",
    "main.py",
    "main.go",
    "main.ts",
];
/// Such files change with every use, and nothing runs them.
const DATA: &[&str] = &["db", "sqlite", "sqlite3", "log"];

/// The project's files that a command names, under their path in the project. A file that is missing in
/// a copy of the project is looked up in `base`, the original. What those files load is not known here.
fn files_of(argv: &[String], root: &Path, base: &Path) -> BTreeMap<String, PathBuf> {
    // Every way the project's folder may be written.
    let mut tops = vec![root.to_path_buf(), base.to_path_buf()];
    tops.extend([root, base].iter().filter_map(|p| p.canonicalize().ok()));
    let place = |p: &Path| -> Option<PathBuf> {
        let under = |p: &Path| tops.iter().find_map(|t| p.strip_prefix(t).ok().map(Path::to_path_buf));
        under(p).or_else(|| under(&p.canonicalize().ok()?))
    };
    let find = |rel: &Path| [root, base].iter().map(|t| t.join(rel)).find(|p| p.exists());
    // Each argument as it is, and its parts: `--dir=tools`, `cd tools && node server.js`.
    let mut words: Vec<String> = vec![];
    for (i, a) in argv.iter().enumerate() {
        let a = a.replace("${PWD}/", "").replace("$PWD/", "");
        words.extend(a.split_once('=').map(|x| x.1.to_string()));
        words.extend(a.split(|c: char| c.is_whitespace() || ";|&()<>\"'`=,:".contains(c)).map(|w| {
            // `-r./setup.js`
            w.find("./").filter(|_| w.starts_with('-')).map_or(w, |i| &w[i..]).to_string()
        }));
        // `python -m tools.server`
        if i > 0 && argv[i - 1] == "-m" {
            words.push(a.replace('.', "/"));
        }
        words.push(a);
    }
    words.retain(|w| !w.is_empty());
    let mut out = BTreeMap::new();
    // A folder that is named may be where the program starts, so the other names count from there too.
    let mut folders = vec![PathBuf::new()];
    let mut at = 0;
    while at < folders.len() && at < 20 {
        for w in &words {
            let Some(rel) = place(&tidy(&root.join(&folders[at]).join(w))) else { continue };
            for end in ["", ".js", ".ts", ".py"] {
                let rel = PathBuf::from(format!("{}{end}", rel.display()));
                let Some(full) = find(&rel) else { continue };
                if full.is_dir() {
                    for e in ENTRIES.iter().map(|e| rel.join(e)) {
                        out.extend(find(&e).map(|p| (e.display().to_string(), p)));
                    }
                    if !folders.contains(&rel) {
                        folders.push(rel);
                    }
                } else if argv.first() == Some(w)
                    || !rel.extension().is_some_and(|e| DATA.iter().any(|d| e.eq_ignore_ascii_case(d)))
                {
                    out.insert(rel.display().to_string(), full);
                }
            }
        }
        at += 1;
    }
    out
}

/// A short, stable folder name for a path.
pub fn fingerprint_text(s: &str) -> String {
    #[allow(deprecated)]
    let mut h = std::hash::SipHasher::new_with_keys(5, 6);
    h.write(s.as_bytes());
    format!("{:016x}", h.finish())
}

pub struct Trust<'a>(pub &'a Home);

impl Trust<'_> {
    fn all(&self) -> BTreeMap<String, String> {
        fs::read(self.0.path("trust.json"))
            .ok()
            .and_then(|b| serde_json::from_slice(&b).ok())
            .unwrap_or_default()
    }

    pub fn has(&self, name: &str, print: &str) -> bool {
        self.all().get(name).is_some_and(|p| p == print)
    }

    pub fn set(&self, name: &str, print: Option<&str>) -> Result<()> {
        let mut all = self.all();
        match print {
            Some(p) => all.insert(name.into(), p.into()),
            None => all.remove(name),
        };
        self.0.write_private("trust.json", &serde_json::to_string_pretty(&all).unwrap())
    }
}

/// The name under which the user allowed the project's check to run although nothing contains it.
/// It goes with the text of the command.
pub fn open_check(root: &Path) -> String {
    format!("open-check:{}", root.display())
}

/// Files whose text goes into the agent's own instructions.
pub const INSTRUCTIONS: &[&str] = &["AGENTS.md", "CLAUDE.md"];

/// What a project would add to the agent, for the user to accept or not.
pub struct ProjectExtras {
    pub name: String,
    pub print: String,
    pub summary: Vec<String>,
}

pub fn project_extras(root: &Path) -> Option<ProjectExtras> {
    extras_of(root, root)
}

/// The same for a copy of the project, under the name of the folder it was copied from.
pub fn extras_of(root: &Path, base: &Path) -> Option<ProjectExtras> {
    let mut summary = vec![];
    let mut files = BTreeMap::new();
    for s in mcp::read(&root.join(".mcp.json")).unwrap_or_default() {
        summary.push(s.summary());
        if s.url.is_empty() {
            files.extend(files_of(&[&[s.command][..], &s.args].concat(), root, base));
        }
    }
    // A file with a mistake is reported when the session starts.
    for h in hooks::read(&root.join(".touchdown/hooks.json"), true).unwrap_or_default() {
        files.extend(files_of(&h.argv, root, base));
        summary.push(format!("run `{}` at {} (inside the sandbox)", h.line(), h.event));
    }
    for s in skills::in_project(root) {
        summary.push(format!("use the skill \"{}\"", s.name));
    }
    for f in INSTRUCTIONS.iter().filter(|f| root.join(f).is_file()) {
        summary.push(format!("give the agent the instructions in {f}"));
    }
    if summary.is_empty() {
        return None;
    }
    let own = [".mcp.json", ".touchdown"].iter().chain(skills::PROJECT_FOLDERS).chain(INSTRUCTIONS);
    files.extend(own.map(|f| (f.to_string(), root.join(f))));
    let print = fingerprint_named(&files);
    Some(ProjectExtras { name: format!("project:{}", base.display()), print, summary })
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;

    #[test]
    fn finds_the_files_that_a_command_names() {
        let d = std::env::temp_dir().join(format!("td-named-{}", std::process::id()));
        let _ = fs::remove_dir_all(&d);
        let root = d.join("app");
        let files = [
            "server.js",
            "tools/server.py",
            "tools/index.js",
            "tools/sub/x.py",
            "my tools/a b.js",
            "data.db",
            "tools/__pycache__/y.js",
            "other.js",
            "src/lib.rs",
        ];
        for f in files {
            fs::create_dir_all(root.join(f).parent().unwrap()).unwrap();
            fs::write(root.join(f), "x").unwrap();
        }
        fs::write(d.join("outside.js"), "x").unwrap();
        std::os::unix::fs::symlink(d.join("outside.js"), root.join("link.js")).unwrap();
        std::os::unix::fs::symlink(&root, d.join("same")).unwrap();
        let named = |line: &[&str]| {
            let argv: Vec<String> = line.iter().map(|s| s.to_string()).collect();
            files_of(&argv, &root, &root).into_keys().collect::<Vec<_>>()
        };
        for line in [
            &["node", "server.js"][..],
            &["node", "./server.js", "--port", "80"],
            &["node", "./server"],
            &["node", "tools/../server.js"],
            &["./server.js"],
            &["sh", "-c", "exec node $PWD/server.js"],
            &["node", "-r./server.js"],
            &["node", root.join("server.js").to_str().unwrap()],
            // The same folder under another name.
            &["node", d.join("same/server.js").to_str().unwrap()],
        ] {
            assert_eq!(named(line), ["server.js"], "{line:?}");
        }
        assert_eq!(
            named(&["uv", "--directory", "tools", "run", "server.py"]),
            ["tools/index.js", "tools/server.py"]
        );
        assert_eq!(
            named(&["uv", "run", "server.py", "--directory=tools"]),
            ["tools/index.js", "tools/server.py"]
        );
        assert_eq!(
            named(&["sh", "-c", "cd tools && cd sub; python x.py"]),
            ["tools/index.js", "tools/sub/x.py"]
        );
        assert_eq!(named(&["python", "-m", "tools.server"]), ["tools/server.py"]);
        assert_eq!(named(&["node", "tools"]), ["tools/index.js"]);
        assert_eq!(named(&["node", "my tools/a b.js"]), ["my tools/a b.js"]);
        assert_eq!(named(&["node", "tools/__pycache__/y.js"]), ["tools/__pycache__/y.js"]);
        assert_eq!(named(&["node", "link.js"]), ["link.js"]);
        // Folders that a server only works on, its data, and files that are not the project's.
        for line in [&["npx", "files", "./src"][..], &["npx", "sql", "data.db"], &["node", "../outside.js"]] {
            assert!(named(line).is_empty(), "{line:?}");
        }
        // A copy of the project may lack files that git ignores.
        let copy = d.join("copy");
        fs::create_dir(&copy).unwrap();
        let argv = ["node".to_string(), "server.js".into()];
        assert_eq!(files_of(&argv, &copy, &root).into_values().collect::<Vec<_>>(), [root.join("server.js")]);
        fs::remove_dir_all(&d).unwrap();
    }
}
