//! Runs commands with the system's own sandbox: `sandbox-exec` on macOS, `bwrap` on Linux.

use crate::config::{Home, user_home};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::OnceLock;

/// What a sandboxed program may do.
#[derive(Clone, Debug, Default)]
pub struct Limits {
    pub write: Vec<PathBuf>,
    /// Inside a writable folder, but still not writable.
    pub protect: Vec<PathBuf>,
    /// Never readable, on top of the usual private folders.
    pub hide: Vec<PathBuf>,
    /// If set, nothing in the home folder can be read except these and common toolchains.
    pub read_only_these: Option<Vec<PathBuf>>,
    pub network: bool,
}

/// Doors to programs outside the sandbox that would do anything they are asked: container services,
/// and on Linux the user's own session.
const DOORS: &[&str] =
    &["/var/run/docker.sock", "/run/docker.sock", "/run/podman", "/run/containerd", "/run/user", "/run/dbus"];

/// Places in the home folder that hold keys, passwords or browser data. Closed in the sandbox and for the
/// tools that open files.
pub(crate) const SECRET_FOLDERS: &[&str] = &[
    ".ssh",
    ".aws",
    ".gnupg",
    ".kube",
    ".azure",
    ".config/gcloud",
    ".config/gh",
    ".config/touchdown",
    ".config/tensorfactory",
    ".docker",
    ".netrc",
    ".pypirc",
    ".git-credentials",
    ".password-store",
    "Library/Keychains",
    "Library/Cookies",
    "Library/Application Support/Google",
    "Library/Application Support/Firefox",
    "Library/Application Support/BraveSoftware",
    ".mozilla",
    ".config/google-chrome",
];
const CACHES: &[&str] = &[
    ".cargo/registry",
    ".cargo/git",
    ".npm",
    ".cache",
    ".pnpm-store",
    ".bun/install",
    ".gradle",
    ".m2",
    "go/pkg",
    "Library/Caches",
    "Library/pnpm",
    ".local/share/pnpm",
    ".yarn",
];
const TOOLCHAINS: &[&str] = &[
    ".cargo",
    ".rustup",
    ".nvm",
    ".pyenv",
    ".bun",
    ".deno",
    ".volta",
    ".asdf",
    ".local/share/mise",
    ".local/bin",
    ".local/share/uv",
    ".rbenv",
    ".fnm",
    "Library/Python",
];

pub fn available() -> bool {
    static OK: OnceLock<bool> = OnceLock::new();
    *OK.get_or_init(|| {
        // Trying it is the only honest test: it can be installed but blocked, for example inside another sandbox.
        wrap(&["true".into()], &Limits::default())
            .is_some_and(|mut c| c.output().is_ok_and(|o| o.status.success()))
    })
}

impl Limits {
    /// For the agent's own shell commands. With `may` they can write to the project's `.git` folder,
    /// except to what makes git start programs.
    pub fn project(root: &Path, network: bool, may: bool) -> Limits {
        let home = user_home();
        let mut write = vec![root.to_path_buf(), PathBuf::from("/private/tmp"), PathBuf::from("/tmp")];
        write.push(std::env::temp_dir());
        write.extend(CACHES.iter().map(|c| home.join(c)));
        let mut protect: Vec<PathBuf> =
            [".brain", ".mcp.json", ".touchdown"].iter().map(|p| root.join(p)).collect();
        const STARTS: &[&str] = &["hooks", "config", "config.worktree"];
        let own = root.join(".git");
        if !may {
            protect.push(own.clone());
        } else if own.exists() {
            protect.extend(STARTS.iter().map(|p| own.join(p)));
        }
        // In a linked git worktree the real git folder lives elsewhere.
        let link = std::fs::read_to_string(root.join(".git")).unwrap_or_default();
        let real = link.strip_prefix("gitdir:").map(|p| root.join(p.trim()));
        let near = |p: &PathBuf| {
            p.ancestors().find(|a| a.file_name().is_some_and(|n| n == ".git")).map(Path::to_path_buf)
        };
        if let Some(git) = real.and_then(|p| near(&p).or_else(|| bare(&p, &own))) {
            if may {
                protect.extend(STARTS.iter().map(|p| git.join(p)));
                write.push(git);
            } else {
                protect.push(git);
            }
        }
        let mut hide = own_secrets(&Home::default_path());
        hide.push(root.join(".brain/sessions"));
        Limits { write, protect, hide, read_only_these: None, network }
    }
}

/// Our own files with keys. The settings folder can be somewhere else than usual.
fn own_secrets(home: &Home) -> Vec<PathBuf> {
    ["keys.toml", "mcp-tokens.json", "chatgpt.json"].iter().map(|f| home.path(f)).collect()
}

/// The git folder behind a worktree of a bare repository, which can have any name. It counts only if it
/// is a git folder and names this very worktree in return.
fn bare(link: &Path, own: &Path) -> Option<PathBuf> {
    let line = |f: &str| std::fs::read_to_string(link.join(f)).ok().map(|s| link.join(s.trim_end()));
    let back = line("gitdir")?.canonicalize().ok()?;
    let git = line("commondir")?.canonicalize().ok()?;
    let is_git = git.join("HEAD").is_file() && git.join("objects").is_dir() && git.join("refs").is_dir();
    (is_git
        && back == own.canonicalize().ok()?
        && link.canonicalize().ok()?.starts_with(git.join("worktrees")))
    .then_some(git)
}

/// Where the private folders really are, and the files that they link to. Many people keep their settings
/// somewhere else and only link to them.
pub(crate) fn secret_folders(home: &Path) -> Vec<PathBuf> {
    let home = real(home);
    let mut all: Vec<PathBuf> = SECRET_FOLDERS.iter().map(|f| real(&home.join(f))).collect();
    for i in 0..all.len() {
        let inside = std::fs::read_dir(&all[i]).into_iter().flatten().flatten();
        let links = inside.filter(|e| e.file_type().is_ok_and(|t| t.is_symlink()));
        all.extend(links.filter_map(|e| e.path().canonicalize().ok()).filter(|p| p.is_file()));
    }
    // A link to the home folder or above would close everything.
    all.retain(|p| !home.starts_with(p));
    all
}

fn real(p: &Path) -> PathBuf {
    p.canonicalize().unwrap_or_else(|_| p.to_path_buf())
}

/// A command that runs `argv` inside the limits, or `None` if this system has no sandbox.
pub fn wrap(argv: &[String], limits: &Limits) -> Option<Command> {
    if cfg!(target_os = "macos") {
        let mut c = Command::new("/usr/bin/sandbox-exec");
        c.arg("-p").arg(mac_profile(limits)).args(argv);
        Some(c)
    } else if cfg!(target_os = "linux") {
        let bwrap = ["/usr/bin/bwrap", "/bin/bwrap", "/usr/local/bin/bwrap"]
            .iter()
            .find(|p| Path::new(p).exists())?;
        let mut c = Command::new(bwrap);
        c.args(linux_args(limits)).args(argv);
        Some(c)
    } else {
        None
    }
}

fn mac_profile(l: &Limits) -> String {
    let home = real(&user_home());
    let q =
        |p: &Path| format!("\"{}\"", real(p).to_string_lossy().replace('\\', "\\\\").replace('"', "\\\""));
    let sub = |p: &Path| format!("(subpath {})", q(p));
    let subs = |v: &[PathBuf]| v.iter().map(|p| sub(p)).collect::<Vec<_>>().join(" ");
    let mut s = String::from("(version 1)\n(allow default)\n(deny file-write*)\n");
    s += "(allow file-write* (literal \"/dev/null\") (literal \"/dev/tty\") (literal \"/dev/ptmx\") \
          (literal \"/dev/dtracehelper\") (regex #\"^/dev/(ttys|fd/|std)\"))\n";
    if !l.write.is_empty() {
        s += &format!("(allow file-write* {})\n", subs(&l.write));
    }
    if !l.protect.is_empty() {
        s += &format!("(deny file-write* {})\n", subs(&l.protect));
    }
    if let Some(only) = &l.read_only_these {
        let mut ok = only.clone();
        ok.extend(TOOLCHAINS.iter().map(|t| home.join(t)));
        s += &format!("(deny file-read-data {})\n(allow file-read-data {})\n", sub(&home), subs(&ok));
    }
    let secret: Vec<_> = secret_folders(&home).into_iter().chain(l.hide.iter().cloned()).collect();
    s += &format!("(deny file-read-data file-write* {})\n", subs(&secret));
    s += "(deny file-read-data file-write* (regex #\"/\\.env(\\.[^/]*)?$\"))\n\
          (allow file-read-data (regex #\"/\\.env\\.(example|sample|template|dist)$\"))\n";
    if !l.write.is_empty() {
        s += &format!(
            "(allow file-write* (require-all (regex #\"/\\.env\\.(example|sample|template|dist)$\") (require-any {})))\n",
            subs(&l.write)
        );
    }
    // Ways to ask another, unsandboxed program to do the work.
    s += "(deny appleevent-send)\n(deny process-exec (literal \"/usr/bin/open\") (literal \"/usr/bin/osascript\") \
          (literal \"/usr/bin/security\") (literal \"/bin/launchctl\") (literal \"/usr/bin/crontab\") \
          (literal \"/usr/bin/at\") (literal \"/usr/bin/sudo\"))\n";
    let doors: Vec<String> =
        DOORS.iter().map(PathBuf::from).chain([home.join(".docker/run")]).map(|p| sub(&p)).collect();
    s += &format!("(deny network-outbound {})\n", doors.join(" "));
    if !l.network {
        s += "(deny network*)\n(allow network-bind network-inbound (local ip \"localhost:*\"))\n\
              (allow network-outbound (remote ip \"localhost:*\"))\n";
        if !l.write.is_empty() {
            s += &format!("(allow network* {})\n", subs(&l.write));
        }
    }
    s
}

fn linux_args(l: &Limits) -> Vec<String> {
    let home = user_home();
    let s = |p: &Path| p.to_string_lossy().into_owned();
    let mut a: Vec<String> = [
        "--die-with-parent",
        "--new-session",
        "--unshare-pid",
        "--ro-bind",
        "/",
        "/",
        "--dev",
        "/dev",
        "--proc",
        "/proc",
    ]
    .iter()
    .map(|x| x.to_string())
    .collect();
    let hide = |a: &mut Vec<String>, p: &Path| {
        if p.is_dir() {
            a.extend(["--tmpfs".into(), s(p)]);
        } else if p.exists() {
            a.extend(["--ro-bind".into(), "/dev/null".into(), s(p)]);
        }
    };
    if let Some(only) = &l.read_only_these {
        hide(&mut a, &home);
        for p in only.iter().cloned().chain(TOOLCHAINS.iter().map(|t| home.join(t))).filter(|p| p.exists()) {
            a.extend(["--ro-bind".into(), s(&p), s(&p)]);
        }
    }
    for p in l.write.iter().filter(|p| p.exists()) {
        a.extend(["--bind".into(), s(p), s(p)]);
    }
    for p in l.protect.iter().filter(|p| p.exists()) {
        a.extend(["--ro-bind".into(), s(p), s(p)]);
    }
    // `/var/run` is often a link, and a mount through a link fails.
    let mut doors: Vec<PathBuf> = DOORS.iter().filter_map(|d| Path::new(d).canonicalize().ok()).collect();
    doors.dedup();
    for p in secret_folders(&home).into_iter().chain(l.hide.iter().map(|p| real(p))).chain(doors) {
        hide(&mut a, &p);
    }
    // The project comes first in the list. Its parts may have `.env` files of their own.
    for (i, root) in l.write.iter().enumerate() {
        let deep = if i == 0 { 5 } else { 1 };
        let walk = ignore::WalkBuilder::new(root)
            .standard_filters(false)
            .max_depth(Some(deep))
            .filter_entry(|e| {
                !matches!(e.file_name().to_str(), Some(".git" | "node_modules" | "target" | ".venv" | "venv"))
            })
            .build();
        for e in walk.flatten().filter(|e| e.depth() > 0) {
            let name = e.file_name().to_string_lossy();
            if name.starts_with(".env") && !crate::redact::is_example(&name) {
                hide(&mut a, e.path());
            }
        }
    }
    if !l.network {
        a.push("--unshare-net".into());
    }
    a.push("--".into());
    a
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::os::unix::net::{UnixListener, UnixStream};

    #[test]
    fn our_own_keys_are_closed_in_any_folder() {
        let home = Home(std::env::temp_dir().join(format!("td-own-{}", std::process::id())));
        for name in ["keys.toml", "mcp-tokens.json", "chatgpt.json"] {
            home.write_private(name, "needle").unwrap();
            assert!(crate::redact::is_secret_file(&home.path(name)), "{name}");
            if available() {
                let mut limits = Limits::project(&std::env::temp_dir(), false, false);
                limits.hide.extend(own_secrets(&home));
                let argv = ["cat".to_string(), home.path(name).to_string_lossy().into_owned()];
                let o = wrap(&argv, &limits).unwrap().output().unwrap();
                assert!(!String::from_utf8_lossy(&o.stdout).contains("needle"), "{name}");
            }
        }
        let limits = Limits::project(&std::env::temp_dir(), false, false);
        assert!(own_secrets(&Home::default_path()).iter().all(|p| limits.hide.contains(p)));
        std::fs::remove_dir_all(&home.0).unwrap();
    }

    #[test]
    fn private_places_are_closed_where_links_lead() {
        let home = std::env::temp_dir().join(format!("td-private-{}", std::process::id()));
        for d in ["dot/azure", "dot/plain", ".docker", ".config"] {
            std::fs::create_dir_all(home.join(d)).unwrap();
        }
        let home = home.canonicalize().unwrap();
        let link = |to: &str, at: &str| std::os::unix::fs::symlink(home.join(to), home.join(at)).unwrap();
        for f in ["dot/azure/token", "dot/login", "dot/plain/notes"] {
            std::fs::write(home.join(f), "needle").unwrap();
        }
        link("dot/azure", ".azure");
        link("dot/login", ".docker/config.json");
        link("dot/plain", ".docker/more");
        link("", ".config/gh");
        let closed = secret_folders(&home);
        assert!(closed.contains(&home.join("dot/azure")) && closed.contains(&home.join("dot/login")));
        // Neither a whole folder behind a link in there, nor the home folder.
        assert!(!closed.iter().any(|p| home.join("dot/plain").starts_with(p)), "{closed:?}");
        if available() {
            let mut limits = Limits::project(&home.join("dot"), false, false);
            // As links, which is how some of them come.
            limits.hide.extend([home.join(".azure"), home.join(".docker/config.json")]);
            for (f, open) in [("dot/azure/token", false), ("dot/login", false), ("dot/plain/notes", true)] {
                let argv = ["cat".to_string(), home.join(f).to_string_lossy().into_owned()];
                let o = wrap(&argv, &limits).unwrap().output().unwrap();
                assert_eq!(String::from_utf8_lossy(&o.stdout).contains("needle"), open, "{f} {o:?}");
            }
        }
        std::fs::remove_dir_all(&home).unwrap();
    }

    /// Runs only where such a service is up, or where the test may stand in for one (as root).
    #[test]
    fn container_services_are_out_of_reach() {
        let system = PathBuf::from("/var/run/docker.sock");
        let _own = UnixListener::bind(&system).ok();
        for door in [system, user_home().join(".docker/run/docker.sock")] {
            if !available() || UnixStream::connect(&door).is_err() {
                eprintln!("nothing answers at {}", door.display());
                continue;
            }
            let py = "import socket, sys; socket.socket(socket.AF_UNIX).connect(sys.argv[1])";
            let argv = ["python3", "-c", py, &door.to_string_lossy()].map(String::from);
            for network in [false, true] {
                let limits = Limits::project(&std::env::temp_dir(), network, true);
                let o = wrap(&argv, &limits).unwrap().output().unwrap();
                let text = String::from_utf8_lossy(&[o.stdout, o.stderr].concat()).into_owned();
                let refused = ["refused", "not permitted", "No such file"].iter().any(|r| text.contains(r));
                assert!(!o.status.success() && refused, "{text:?}");
            }
            eprintln!("{} was there and stayed out of reach", door.display());
        }
    }
}
