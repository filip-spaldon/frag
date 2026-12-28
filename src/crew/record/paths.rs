//! Which files a command may touch: the ones it names, and the ones a script it runs names.

use crate::fs_safe::read_regular;
use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};

const MAX_PATHS: usize = 200;
const MAX_TEXT: usize = 64 * 1024;
const MAX_PATTERNS: usize = 20;
/// Bytes of a word that holds a variable. No path is longer.
const MAX_VALUE: usize = 4096;
const SYSTEM: [&str; 4] = ["/proc", "/sys", "/dev", "/usr/lib"];

/// The files and folders `line` names, with symlinks in their folders resolved. A symlink that is named itself
/// is followed by the file it leads to. Paths that are certain come first.
pub fn paths_in_command(line: &str, cwd: &Path, home: &Path) -> Vec<PathBuf> {
    let mut found = Found::new(cwd, home);
    // The files the line itself names come before those its texts speak of, however long these are.
    let (line, texts) = apart_from_texts(line);
    for text in [line, texts] { found.read(&text[..text.floor_char_boundary(MAX_TEXT)], false); }
    let Found { mut sure, maybe, .. } = found;
    sure.extend(maybe);
    sure.truncate(MAX_PATHS);
    sure
}

/// The lines of commands, and the here-documents between them. A line that only looks like the start of one does no
/// harm: both parts are read.
fn apart_from_texts(text: &str) -> (String, String) {
    let (mut commands, mut texts) = (String::new(), String::new());
    let mut ends = std::collections::VecDeque::new();
    for line in text.split_inclusive('\n') {
        if let Some(end) = ends.front() {
            match line.trim_start_matches('\t').strip_prefix(end).filter(|rest| rest.trim_end().chars().all(|c| "'\")".contains(c))) {
                Some(rest) => { commands.push_str(rest); ends.pop_front(); }
                None => texts.push_str(line),
            }
            continue;
        }
        commands.push_str(line);
        for start in line.replace("<<<", "").split("<<").skip(1) {
            let name = start.trim_start_matches(['-', ' ', '\'', '"', '\\']);
            let name = name.split(|c: char| !c.is_alphanumeric() && c != '_').next().unwrap_or_default();
            if !name.is_empty() { ends.push_back(name.to_owned()); }
        }
    }
    (commands, texts)
}

/// The same for the text of a script. Scripts it starts itself are not read.
pub fn paths_in_script(file: &Path, cwd: &Path, home: &Path) -> Vec<PathBuf> {
    let mut found = Found::new(cwd, home);
    found.script(file);
    found.sure
}

enum Token {
    Word { text: String, quoted: bool },
    /// `>`: the next word is a file.
    Into,
    /// The end of one simple command.
    End,
}

/// Splits shell text. The rules are loose enough for the lines of other languages, and a quote without its
/// end only separates words.
fn tokens(text: &str) -> Vec<Token> {
    fn flush(word: &mut String, quoted: &mut bool, out: &mut Vec<Token>) {
        if !word.is_empty() { out.push(Token::Word { text: std::mem::take(word), quoted: *quoted }); }
        *quoted = false;
    }
    let joins = |c: char| c.is_alphanumeric() || "/._-$~=*".contains(c);
    let (mut out, mut word, mut quoted, mut rest) = (Vec::new(), String::new(), false, text);
    while let Some(c) = rest.chars().next() {
        rest = &rest[c.len_utf8()..];
        match c {
            '\'' | '"' => match quote_end(rest, c) {
                Some(end) => {
                    if word.ends_with(|c| !joins(c) && c != '}') { flush(&mut word, &mut quoted, &mut out); }
                    if c == '"' { word.push_str(&rest[..end].replace("\\\"", "\"")); } else { word.push_str(&rest[..end]); }
                    quoted = true;
                    rest = &rest[end + 1..];
                    if !rest.starts_with(|c| joins(c) || c == '"' || c == '\'') { flush(&mut word, &mut quoted, &mut out); }
                }
                None => flush(&mut word, &mut quoted, &mut out),
            },
            '\\' => if let Some(next) = rest.chars().next() {
                rest = &rest[next.len_utf8()..];
                if next != '\n' { word.push(next); }
            },
            '#' if word.is_empty() => rest = rest.find('\n').map_or("", |end| &rest[end..]),
            ';' | '|' | '&' | '\n' | '(' | ')' | '`' | '>' => {
                flush(&mut word, &mut quoted, &mut out);
                out.push(if c == '>' { Token::Into } else { Token::End });
            }
            '<' | ',' | '[' | ']' => flush(&mut word, &mut quoted, &mut out),
            c if c.is_whitespace() => flush(&mut word, &mut quoted, &mut out),
            c => word.push(c),
        }
    }
    flush(&mut word, &mut quoted, &mut out);
    out
}

fn quote_end(text: &str, quote: char) -> Option<usize> {
    let mut escaped = false;
    text.char_indices().find(|(_, c)| {
        let end = *c == quote && !escaped;
        escaped = quote == '"' && *c == '\\' && !escaped;
        end
    }).map(|(at, _)| at)
}

struct Arg { text: String, quoted: bool, into: bool }

impl Arg {
    fn option(&self) -> bool { self.text.starts_with('-') }
}

struct Found<'a> {
    cwd: PathBuf,
    home: &'a Path,
    variables: HashMap<String, String>,
    /// Paths with a folder in their name, files that exist and targets of `>`.
    sure: Vec<PathBuf>,
    /// Plain words that may become files in the current folder.
    maybe: Vec<PathBuf>,
    patterns: usize,
}

impl<'a> Found<'a> {
    fn new(cwd: &Path, home: &'a Path) -> Self {
        let variables = HashMap::from([("HOME".into(), home.to_string_lossy().into_owned()),
            ("PWD".into(), cwd.to_string_lossy().into_owned())]);
        Self { cwd: cwd.to_path_buf(), home, variables, sure: Vec::new(), maybe: Vec::new(), patterns: 0 }
    }

    fn read(&mut self, text: &str, script: bool) {
        let (mut args, mut into) = (Vec::new(), false);
        for token in tokens(text) {
            match token {
                Token::Word { text, quoted } => args.push(Arg { text, quoted, into: std::mem::take(&mut into) }),
                Token::Into => into = true,
                Token::End => {
                    into = false;
                    self.simple(&std::mem::take(&mut args), script);
                }
            }
        }
        self.simple(&args, script);
    }

    /// One command with its arguments, or one piece of a script's line.
    fn simple(&mut self, args: &[Arg], script: bool) {
        for arg in args { self.assign(&arg.text); }
        let assigned = |arg: &Arg| arg.text.split_once('=').is_some_and(|(name, _)| is_name(name));
        let Some(first) = args.iter().position(|arg| !assigned(arg)) else {
            return args.iter().for_each(|arg| self.word(arg, script));
        };
        if args[first].text == "cd" {
            if let Some(folder) = args.get(first + 1).and_then(|arg| self.path(&arg.text)?.canonicalize().ok()).filter(|p| p.is_dir()) {
                self.variables.insert("PWD".into(), folder.to_string_lossy().into_owned());
                self.cwd = folder;
            }
            return;
        }
        let target = self.copied_into(args);
        for (at, arg) in args.iter().enumerate() {
            if (at != first || arg.text.contains('/')) && Some(at) != target { self.word(arg, script); }
        }
        if script { return; }
        let file = |found: &Self, arg: &Arg| found.path(&arg.text).filter(|path| path.is_file());
        let run = match args.iter().position(|arg| is_interpreter(&arg.text)) {
            Some(at) => args[at + 1..].iter().filter(|arg| !arg.option()).find_map(|arg| file(self, arg)),
            None => file(self, &args[first]).filter(|_| args[first].text.contains('/')),
        };
        if let Some(run) = run {
            let cwd = self.cwd.clone();
            self.script(&run);
            self.cwd = cwd;
        }
    }

    /// `cp x folder/` writes `folder/x`. Adds these files and gives the argument that is the folder.
    fn copied_into(&mut self, args: &[Arg]) -> Option<usize> {
        let command = args.iter().position(|arg| matches!(arg.text.as_str(), "cp" | "mv" | "install" | "ln"))?;
        let named: Vec<_> = (command + 1..args.len()).filter(|at| !args[*at].option() && !args[*at].into).collect();
        let option = args.iter().position(|arg| matches!(arg.text.as_str(), "-t" | "--target-directory"));
        let target = option.map(|at| at + 1).filter(|at| *at < args.len()).or(named.last().copied())?;
        let folder = self.path(&args[target].text).filter(|path| path.is_dir())?;
        let mut whole = named.len() < 2;
        for source in named.into_iter().filter(|at| *at != target).map(|at| &args[at].text) {
            // `cp dir/. folder` writes the content of dir straight into the folder.
            whole |= matches!(source.rsplit('/').next(), Some("." | ".."));
            let Some(path) = self.path(source) else { continue };
            for path in if is_pattern(&path) { self.matching(&path) } else { vec![path] } {
                if let Some(name) = path.file_name() { self.push(&folder.join(name), true); }
            }
        }
        (!whole).then_some(target)
    }

    fn assign(&mut self, word: &str) {
        if let Some((name, value)) = word.split_once('=') && is_name(name) && let Some(value) = self.expanded(value) {
            self.variables.insert(name.into(), value);
        }
    }

    fn word(&mut self, arg: &Arg, script: bool) {
        if let Some((_, value)) = arg.text.split_once('=') { self.add(value, arg.into, script); }
        if !arg.option() { self.add(&arg.text, arg.into, script); }
        if arg.quoted && arg.text.contains(|c: char| c.is_whitespace() || "'\"()>".contains(c)) { self.read(&arg.text, script); }
    }

    fn add(&mut self, word: &str, into: bool, script: bool) {
        let Some(path) = self.path(word) else { return };
        let folder = word.contains(['/', '$']) || word.starts_with('~');
        if is_pattern(&path) {
            // `/*` begins a comment in many languages; as a pattern it would name the whole system.
            let system = path.parent() == Some(Path::new("/"));
            if !system && (folder || !script) {
                for path in self.matching(&path) { self.push(&path, true); }
            }
        } else if into || folder || path.symlink_metadata().is_ok() {
            self.push(&path, true);
        } else if !script && word.contains(char::is_alphabetic) {
            self.push(&path, false);
        }
    }

    fn push(&mut self, path: &Path, sure: bool) {
        for path in resolved(path) {
            if self.sure.contains(&path) { continue; }
            if sure { self.maybe.retain(|other| *other != path); }
            let list = if sure { &mut self.sure } else { &mut self.maybe };
            if list.len() < MAX_PATHS && !list.contains(&path) { list.push(path); }
        }
    }

    fn path(&self, word: &str) -> Option<PathBuf> {
        let word = self.expanded(word).filter(|word| !word.is_empty() && !word.contains('\0'))?;
        Some(match word.strip_prefix('~') {
            Some(rest) if rest.is_empty() || rest.starts_with('/') => self.home.join(rest.trim_start_matches('/')),
            _ => self.cwd.join(word),
        })
    }

    /// The word with its variables. None if one is not known, or if it gets too long: `b=$a$a; c=$b$b` doubles each time.
    fn expanded(&self, word: &str) -> Option<String> {
        let mut parts = word.split('$');
        let mut out = parts.next()?.to_owned();
        for part in parts {
            let (name, rest) = part.strip_prefix('{').and_then(|part| part.split_once('}'))
                .unwrap_or_else(|| part.split_at(part.find(|c: char| !c.is_ascii_alphanumeric() && c != '_').unwrap_or(part.len())));
            let value = self.variables.get(name)?;
            if out.len() + value.len() + rest.len() > MAX_VALUE { return None; }
            out.push_str(value);
            out.push_str(rest);
        }
        Some(out)
    }

    /// The files a path with `*` or `?` stands for.
    fn matching(&mut self, path: &Path) -> Vec<PathBuf> {
        self.patterns += 1;
        if self.patterns > MAX_PATTERNS { return Vec::new(); }
        let mut found = vec![PathBuf::new()];
        for part in path.components() {
            let name = part.as_os_str().to_string_lossy();
            if !name.contains(['*', '?']) {
                for path in &mut found { path.push(part); }
                continue;
            }
            let pattern = regex::escape(&name).replace(r"\*", ".*").replace(r"\?", ".");
            let Ok(pattern) = regex::Regex::new(&format!("(?s)^{pattern}$")) else { return Vec::new() };
            found = found.iter().flat_map(|folder| {
                let mut names: Vec<_> = fs::read_dir(folder).into_iter().flatten().flatten().map(|entry| entry.file_name())
                    .filter(|file| file.to_str().is_some_and(|file| pattern.is_match(file) && (name.starts_with('.') || !file.starts_with('.'))))
                    .collect();
                names.sort();
                names.into_iter().map(|file| folder.join(file)).collect::<Vec<_>>()
            }).take(MAX_PATHS).collect();
        }
        found
    }

    fn script(&mut self, file: &Path) {
        let Some(real) = resolved(file).pop() else { return };
        let Ok((_, mut bytes)) = read_regular(&real, MAX_TEXT as u64) else { return };
        bytes.truncate(MAX_TEXT);
        if bytes.contains(&0) { return; }
        for line in String::from_utf8_lossy(&bytes).lines() { self.read(line, true); }
    }
}

fn is_name(text: &str) -> bool {
    !text.is_empty() && !text.starts_with(|c: char| c.is_ascii_digit()) && text.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')
}

fn is_pattern(path: &Path) -> bool { path.to_string_lossy().contains(['*', '?']) }

fn is_interpreter(word: &str) -> bool {
    let name = word.rsplit('/').next().unwrap_or(word);
    word == "." || matches!(name.trim_end_matches(|c: char| c.is_ascii_digit() || c == '.'), "sh" | "bash" | "zsh" | "fish"
        | "dash" | "ksh" | "source" | "python" | "node" | "deno" | "bun" | "perl" | "ruby" | "lua" | "php")
}

/// The path under its real folder, and what it leads to if it is a symlink. Empty when not even its folder is there.
pub fn resolved(path: &Path) -> Vec<PathBuf> {
    let own = match (path.parent().map(Path::canonicalize), path.file_name()) {
        (Some(Ok(folder)), Some(name)) if folder.is_dir() && name.len() < 256 => folder.join(name),
        (_, None) => match path.canonicalize() { Ok(path) => path, Err(_) => return Vec::new() },
        _ => return Vec::new(),
    };
    let real = own.is_symlink().then(|| own.canonicalize().ok()).flatten();
    std::iter::once(own).chain(real).filter(|path| !SYSTEM.iter().any(|system| path.starts_with(system))).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Fixture { _dir: tempfile::TempDir, cwd: PathBuf, home: PathBuf, system: PathBuf }

    /// A home with a config folder, a project below it and a folder in place of `/usr/local/bin`.
    fn fixture() -> Fixture {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let (home, system) = (root.join("home"), root.join("bin"));
        let cwd = home.join("project");
        for folder in [&cwd, &system, &home.join(".config/hypr")] { fs::create_dir_all(folder).unwrap(); }
        for file in ["a", "x", "my file.txt"] { fs::write(cwd.join(file), file).unwrap(); }
        Fixture { _dir: dir, cwd, home, system }
    }

    impl Fixture {
        fn command(&self, line: &str) -> Vec<PathBuf> { paths_in_command(line, &self.cwd, &self.home) }

        #[track_caller]
        fn names(&self, line: &str, expected: &[PathBuf]) {
            let found = self.command(line);
            for path in expected { assert!(found.contains(path), "{line}: no {} in {found:?}", path.display()); }
        }
    }

    #[test]
    fn finds_paths() {
        let f = fixture();
        let (cwd, home) = (&f.cwd, &f.home);
        f.names(&format!("install -m755 a {}/b", f.system.display()), &[cwd.join("a"), f.system.join("b")]);
        let copied = f.command("cp x ~/.config/hypr/");
        assert_eq!(copied, [home.join(".config/hypr/x"), cwd.join("x")], "the target is the file inside the folder");
        f.names("cp -t ~/.config/hypr a x", &[home.join(".config/hypr/a"), home.join(".config/hypr/x")]);
        f.names("echo a >> \"$HOME/.bashrc\"", &[home.join(".bashrc")]);
        f.names("echo a >~/.zshrc 2>&1", &[home.join(".zshrc")]);
        f.names("tee /etc/x", &[Path::new("/etc").canonicalize().unwrap().join("x")]);
        f.names("mv a b", &[cwd.join("a"), cwd.join("b")]);
        f.names("rm 'my file.txt' \"${HOME}/new file\" my\\ file.txt", &[cwd.join("my file.txt"), home.join("new file")]);
        f.names("curl --output=../down.html https://example.com/x/y", &[home.join("down.html")]);
        f.names("cd ~/.config && F=hypr/bindings.lua; sed -i s/a/b/ \"$F\"", &[home.join(".config/hypr/bindings.lua")]);
        f.names("bash -c \"echo hi > ~/.profile\"", &[home.join(".profile")]);
        f.names("rm -rf ~/.config/hypr", &[home.join(".config/hypr")]);
        f.names("cp -r hypr/. ~/.config/hypr", &[home.join(".config/hypr")]);
        assert!(f.command("cat /proc/self/status /sys/power/state /usr/lib/os-release > /dev/null").iter()
            .all(|path| path.starts_with(home)), "system folders are left out");
        assert!(!f.command("cat ~/none/file").contains(&home.join("none/file")), "neither the file nor its folder is there");
    }

    #[test]
    fn a_long_text_hides_no_file_of_its_line() {
        let f = fixture();
        let imports = (0..300).map(|n| format!("import './m{n}.js'; // it's /* all */\n")).collect::<String>();
        for text in [imports.as_str(), &"x".repeat(80 << 10)] {
            let line = format!("cat > new.js <<'EOF'\n{text}\nEOF\ncat > ~/plan.txt <<'EOF'\nx\nEOF\nrm a");
            f.names(&line, &[f.cwd.join("new.js"), f.home.join("plan.txt"), f.cwd.join("a")]);
            f.names(&format!("bash -lc \"{}\"", line.replace("*/", "")), &[f.cwd.join("new.js"), f.home.join("plan.txt"), f.cwd.join("a")]);
        }
        // What a program gets as its text can name files that it writes.
        f.names("python3 - <<'EOF'\nopen('/etc/x')\nEOF", &[Path::new("/etc").canonicalize().unwrap().join("x")]);
        assert!(f.command("cat > a <<'EOF'\n/* text */\nEOF").iter().all(|path| path.starts_with(&f.home)));
    }

    #[test]
    fn finds_paths_behind_patterns_and_links() {
        let f = fixture();
        let config = f.home.join(".config");
        for file in ["one.conf", "two.conf", "three.txt"] { fs::write(config.join(file), "").unwrap(); }
        assert_eq!(f.command("rm ~/.config/*.conf"), [config.join("one.conf"), config.join("two.conf")]);
        fs::create_dir_all(f.home.join("dots/app")).unwrap();
        fs::write(f.home.join("dots/rc"), "").unwrap();
        std::os::unix::fs::symlink(f.home.join("dots/app"), config.join("app")).unwrap();
        std::os::unix::fs::symlink(f.home.join("dots/rc"), f.home.join(".rc")).unwrap();
        assert_eq!(f.command("touch ~/.config/app/a.conf"), [f.home.join("dots/app/a.conf")]);
        assert_eq!(f.command("rm ~/.rc"), [f.home.join(".rc"), f.home.join("dots/rc")], "the link and what it leads to");
    }

    #[test]
    fn finds_paths_in_a_script() {
        let f = fixture();
        let script = f.cwd.join("fix.py");
        fs::write(&script, "import os\n# don't read ~/.ignored\np = os.path.expanduser('~/.config/a.toml')\n\
            open(p, 'w').write(\"it's\")\nfor q in [\"~/.config/b.toml\", \"~/.config/c.toml\"]: pass\n").unwrap();
        let config = f.home.join(".config");
        let found = paths_in_script(&script, &f.cwd, &f.home);
        assert_eq!(found, [config.join("a.toml"), config.join("b.toml"), config.join("c.toml")]);
        for line in ["python fix.py", "timeout 5 python3.14 -u fix.py", "cd .. && python3 project/fix.py"] {
            f.names(line, &[script.clone(), config.join("a.toml")]);
        }
        fs::write(f.cwd.join("run.sh"), "python fix.py\nconf=\"$HOME/.config\"\necho x > \"$conf/d.toml\"\n").unwrap();
        f.names("./run.sh", &[f.cwd.join("run.sh"), config.join("d.toml"), script.clone()]);
        assert!(!f.command("./run.sh").contains(&config.join("a.toml")), "only one level of scripts is read");
        assert!(!f.command("cat fix.py").contains(&config.join("a.toml")), "a file that is only read is no script");
    }

    #[test]
    fn garbage_is_harmless() {
        let f = fixture();
        for line in ["", "'", "\"a", "cp 'a ~/.bashrc", "\\", "${", "$", "~", "<<<>>>&&||;;", "a\0b/c", "*/*/*/*", "\u{1F600}/\u{e9}"] {
            f.command(line);
        }
        // Each variable is twice as long as the one before.
        let doubles = (0..60).map(|n| format!("v{}=$v{n}$v{n}; ", n + 1)).collect::<String>();
        f.names(&format!("v0=xx; {doubles} cp $v60 ~/.bashrc; rm a"), &[f.home.join(".bashrc"), f.cwd.join("a")]);
        let mut found = Found::new(&f.cwd, &f.home);
        found.read(&format!("v0=xx; {doubles}"), false);
        assert!(found.variables.values().all(|value| value.len() <= MAX_VALUE));
        f.names("cat <<EOF > ~/.a\ndon't\nEOF\ncp a ~/.b", &[f.home.join(".a"), f.home.join(".b")]);
        let start = std::time::Instant::now();
        let long = format!("cp a ~/.bashrc {}", "word/ '\"* ".repeat(100_000));
        let found = f.command(&long);
        assert!(found.contains(&f.home.join(".bashrc")) && found.len() <= MAX_PATHS);
        let many = (0..1000).map(|n| format!("n{n} ")).collect::<String>();
        let found = f.command(&format!("{many}; rm ~/.bashrc"));
        assert_eq!((found.len(), &found[0]), (MAX_PATHS, &f.home.join(".bashrc")), "real paths come before plain words");
        fs::write(f.cwd.join("tool"), b"\x7fELF\0 /etc/passwd ").unwrap();
        assert!(paths_in_script(&f.cwd.join("tool"), &f.cwd, &f.home).is_empty());
        assert!(paths_in_script(&f.cwd, &f.cwd, &f.home).is_empty());
        assert!(start.elapsed() < std::time::Duration::from_secs(5));
    }
}
