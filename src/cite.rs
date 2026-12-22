//! Finds the places in the target that a text mentions.

use std::ops::Range;
use std::path::{Path, PathBuf};
use std::sync::LazyLock;

use regex::Regex;

use crate::message::{Call, Message};
use crate::tools::resolve;

const MAX_CITES: usize = 500;

#[derive(Debug, Clone, PartialEq)]
pub struct Cite {
    /// As it is shown: relative to the target.
    pub label: String,
    pub path: PathBuf,
    pub line: Option<usize>,
}

fn cite(root: &Path, path: &str, line: Option<usize>) -> Option<Cite> {
    let path = resolve(root, path).ok().filter(|p| p.is_file())?;
    let mut label = path.strip_prefix(root).ok()?.display().to_string();
    if let Some(line) = line {
        label.push_str(&format!(":{line}"));
    }
    Some(Cite { label, path, line })
}

/// Where the text names files of the target. Only files that exist count, so ordinary words do not.
pub fn places(root: &Path, text: &str) -> impl Iterator<Item = (Range<usize>, Cite)> {
    static WORD: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r#"([^\s:,;|*`'"()\[\]{}<>=]*[./][^\s:,;|*`'"()\[\]{}<>=]*)(?::(\d{1,9})(?:[-–]\d{1,9})?)?"#)
            .unwrap()
    });
    WORD.captures_iter(text).filter_map(move |word| {
        let (all, path) = (word.get(0)?, word[1].trim_end_matches(['.', '!', '?']));
        let line = word.get(2);
        let end = if line.is_some() { all.end() } else { all.start() + path.len() };
        Some((all.start()..end, cite(root, path, line.and_then(|l| l.as_str().parse().ok()))?))
    })
}

/// The files named in the text, in order and each place once.
pub fn find(root: &Path, text: &str) -> Vec<Cite> {
    let mut found = Vec::new();
    for (_, cite) in places(root, text) {
        if !found.contains(&cite) {
            found.push(cite);
            if found.len() == MAX_CITES {
                break;
            }
        }
    }
    found
}

/// Files that the answer names although no call opened them, as far as the calls show.
pub fn unopened<'a>(root: &Path, answer: &str, history: impl Iterator<Item = &'a Message>) -> Vec<String> {
    let mut files: Vec<String> = Vec::new();
    for cite in find(root, answer) {
        let file = cite.path.strip_prefix(root).unwrap_or(&cite.path).display().to_string();
        if !files.contains(&file) {
            files.push(file);
        }
    }
    for message in history {
        if let Message::Tool { call, content, failed: false, .. } = message {
            files.retain(|file| !opens(root, call, content, file));
        }
    }
    files
}

fn opens(root: &Path, call: &Call, output: &str, file: &str) -> bool {
    // A line of the file, as search and grep show it.
    let hit = || {
        output.lines().any(|l| {
            let l = l.strip_prefix("/target/").or(l.strip_prefix("./")).unwrap_or(l);
            let rest = l.strip_prefix(file).and_then(|r| r.strip_prefix(':'));
            rest.is_some_and(|r| r.starts_with(|c: char| c.is_ascii_digit()))
        })
    };
    let arg = |name: &str| call.args[name].as_str().unwrap_or_default();
    match call.name.as_str() {
        "read" => resolve(root, arg("path")).is_ok_and(|p| p == root.join(file)),
        "search" => hit(),
        "exec" => reads(arg("command"), file) || hit(),
        _ => false,
    }
}

/// Whether a shell command names the file, or a pattern that matches it, other than to list it. The directory is not
/// compared, because the command may have changed it.
pub fn reads(command: &str, file: &str) -> bool {
    let name = file.rsplit('/').next().unwrap_or(file);
    command.split([';', '|', '&', '\n']).any(|part| {
        let mut words = part.split_whitespace();
        let program = words.next().unwrap_or_default();
        !matches!(program, "ls" | "find" | "wc" | "stat" | "file" | "du" | "test" | "echo" | "tree")
            && words.any(|word| {
                let word = word.trim_matches(['"', '\'', '(', ')', '<']);
                let last = word.rsplit('/').next().unwrap_or(word);
                let pattern = regex::escape(last).replace(r"\*", ".*").replace(r"\?", ".");
                last == name
                    || last.contains(['*', '?']) && Regex::new(&format!("^{pattern}$")).is_ok_and(|p| p.is_match(name))
            })
    })
}

/// The file that was read, or whatever the call and its output mention.
pub fn of_call(root: &Path, call: &Call, output: &str) -> Vec<Cite> {
    if call.name == "read" {
        let line = call.args["offset"].as_u64().unwrap_or(1) as usize;
        return call.args["path"].as_str().and_then(|p| cite(root, p, Some(line))).into_iter().collect();
    }
    find(root, &format!("{} {output}", call.summary()))
}

/// The command that shows the place in the analyst's editor. Editors disagree on how to name a line.
pub fn editor(editor: &str, cite: &Cite) -> Vec<String> {
    let mut command: Vec<String> = editor.split_whitespace().map(str::to_owned).collect();
    if command.is_empty() {
        command.push("vi".into());
    }
    let name = Path::new(&command[0]).file_name().unwrap_or_default().to_string_lossy().into_owned();
    let path = cite.path.display().to_string();
    let Some(line) = cite.line else {
        command.push(path);
        return command;
    };
    match name.as_str() {
        "code" | "code-insiders" | "codium" | "cursor" | "windsurf" => {
            command.extend(["--goto".into(), format!("{path}:{line}")]);
        }
        "hx" | "helix" | "subl" | "zed" => command.push(format!("{path}:{line}")),
        _ => command.extend([format!("+{line}"), path]),
    }
    command
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn finds_only_files_of_the_target() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().canonicalize().unwrap().join("code");
        std::fs::create_dir_all(root.join("app")).unwrap();
        std::fs::write(root.join("app/a.py"), "").unwrap();
        std::fs::write(root.join("Makefile.am"), "").unwrap();
        std::fs::write(tmp.path().join("out.py"), "").unwrap();
        let text = "In `app/a.py:7`, (./app/a.py:7-9) and /target/app/a.py:12: e.g. see app/a.py. Not ../out.py:1, \
                    /etc/hosts, app/b.py:3 or app/. Also Makefile.am!";
        let labels: Vec<String> = find(&root, text).into_iter().map(|c| c.label).collect();
        assert_eq!(labels, ["app/a.py:7", "app/a.py:12", "app/a.py", "Makefile.am"]);

        let call = Call { id: String::new(), name: "read".into(), args: json!({"path": "app/a.py", "offset": 40}) };
        assert_eq!(of_call(&root, &call, "40\tMakefile.am\n")[0].label, "app/a.py:40");
        assert_eq!(of_call(&root, &call, "40\tMakefile.am\n").len(), 1);
    }

    #[test]
    fn editors() {
        let cite = Cite { label: "a:3".into(), path: "/t/a b".into(), line: Some(3) };
        assert_eq!(editor("nvim -R", &cite), ["nvim", "-R", "+3", "/t/a b"]);
        assert_eq!(editor("/usr/local/bin/code -w", &cite), ["/usr/local/bin/code", "-w", "--goto", "/t/a b:3"]);
        assert_eq!(editor("hx", &cite), ["hx", "/t/a b:3"]);
        assert_eq!(editor("", &Cite { line: None, ..cite }), ["vi", "/t/a b"]);
    }

    #[test]
    fn names_files_that_were_never_opened() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().canonicalize().unwrap();
        std::fs::create_dir(root.join("src")).unwrap();
        for file in ["a.rs", "b.rs"] {
            std::fs::write(root.join("src").join(file), "x\n").unwrap();
        }
        let check = |name: &str, args: serde_json::Value, content: &str, failed| {
            let call = Call { id: String::new(), name: name.into(), args };
            let history = [Message::Tool { call, content: content.into(), failed }];
            unopened(&root, "see src/a.rs:1-3, src/a.rs:7 and src/gone.rs", history.iter()).is_empty()
        };
        let exec = |command: &str, output: &str| check("exec", json!({"command": command}), output, false);
        assert!(check("read", json!({"path": "/target/src/a.rs"}), "1\tx", false));
        assert!(!check("read", json!({"path": "src/a.rs"}), "error", true));
        assert!(!check("read", json!({"path": "src/b.rs"}), "see src/a.rs:1", false));
        assert!(check("search", json!({"pattern": "x"}), "src/a.rs:1: x\n", false));
        assert!(exec("cd src && sed -n '1,20p' a.rs", "x"));
        assert!(exec("ls; cat /target/src/*.rs | head", "x"));
        assert!(exec("grep -rn x .", "./src/a.rs:1:x"));
        assert!(!exec("ls src/a.rs; wc -l src/*.rs; cat src/b.rs", "1 src/a.rs"));
        assert!(!check("scan_findings", json!({}), "src/a.rs:1: x", false));
    }
}
