//! Shows a file in the user's file manager, marked there. It is never opened or run.

use anyhow::{Context, Result};
use std::ffi::{OsStr, OsString};
use std::os::unix::{ffi::OsStrExt, process::CommandExt};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

/// What became of a file that was to be shown.
#[derive(Debug, PartialEq, Eq)]
pub enum Shown {
    File,
    /// The file is gone: its nearest folder that is still there.
    Folder(PathBuf),
    /// There is nothing to show it on. The caller copies the path instead.
    NoDesktop,
}

/// The environment and the programs, so that a test reaches nothing real.
pub struct Desktop<'a> {
    pub var: &'a dyn Fn(&str) -> Option<OsString>,
    /// The only folder programs are taken from. None: those of `PATH`.
    pub bin: Option<&'a Path>,
}

pub fn reveal(path: &Path) -> Result<Shown> {
    // No test opens anything.
    if cfg!(test) { return Ok(Shown::NoDesktop); }
    Desktop { var: &|name| std::env::var_os(name), bin: None }.reveal(path)
}

impl Desktop<'_> {
    pub fn reveal(&self, path: &Path) -> Result<Shown> {
        let set = |name: &str| (self.var)(name).is_some_and(|value| !value.is_empty());
        let mac = cfg!(target_os = "macos");
        if ["SSH_CONNECTION", "SSH_CLIENT", "SSH_TTY"].into_iter().any(set) || !mac && !set("WAYLAND_DISPLAY") && !set("DISPLAY") { return Ok(Shown::NoDesktop); }
        // Absolute, so that no program takes it for an option.
        let path = std::path::absolute(path)?;
        // Not what a link points to: the link is what changed.
        let Ok(found) = path.symlink_metadata() else {
            let folder = path.ancestors().skip(1).find(|folder| folder.is_dir()).context("no folder of it is left")?.to_owned();
            self.open(&folder)?;
            return Ok(Shown::Folder(folder));
        };
        if found.is_dir() {
            self.open(&path)?;
        } else if mac {
            self.mark(&path)?;
        } else {
            self.select(&path)?;
        }
        Ok(Shown::File)
    }

    fn open(&self, folder: &Path) -> Result<()> {
        // On macOS a folder with an extension can be a program, also one around a file that is gone: it is only marked.
        if cfg!(target_os = "macos") {
            return if folder.extension().is_some() { self.mark(folder) } else { self.start("open", &[folder.as_os_str()]).context("cannot start open") };
        }
        self.start("xdg-open", &[folder.as_os_str()]).context("cannot start xdg-open")
    }

    /// Of macOS: shows it in its folder.
    fn mark(&self, path: &Path) -> Result<()> { self.start("open", &[OsStr::new("-R"), path.as_os_str()]).context("cannot start open") }

    /// The default manager is asked itself where its way is known: more than one can answer the name on the bus.
    fn select(&self, path: &Path) -> Result<()> {
        let query = self.command("xdg-mime").args(["query", "default", "inode/directory"]).stderr(Stdio::null()).output();
        let manager = query.map(|out| String::from_utf8_lossy(&out.stdout).trim().to_owned()).unwrap_or_default();
        let known: Option<(&str, &[&str])> = match manager.as_str() {
            "com.thisisgm.flea.desktop" => Some(("flea", &["--gui", "--select"])),
            "org.gnome.Nautilus.desktop" => Some(("nautilus", &["--select"])),
            "org.kde.dolphin.desktop" => Some(("dolphin", &["--select"])),
            "nemo.desktop" => Some(("nemo", &[])),
            _ => None,
        };
        if let Some((program, options)) = known {
            let args: Vec<&OsStr> = options.iter().map(OsStr::new).chain([path.as_os_str()]).collect();
            if self.start(program, &args).is_ok() { return Ok(()); }
        }
        let uri = uri(path);
        let bus = ["--user", "call", "org.freedesktop.FileManager1", "/org/freedesktop/FileManager1", "org.freedesktop.FileManager1", "ShowItems", "ass", "1", &uri, ""];
        if self.command("busctl").args(bus).stdout(Stdio::null()).stderr(Stdio::null()).status().is_ok_and(|status| status.success()) { return Ok(()); }
        self.open(path.parent().unwrap_or(path))
    }

    /// Apart from the terminal and its signals.
    fn command(&self, name: &str) -> Command {
        let mut command = Command::new(self.bin.map_or_else(|| PathBuf::from(name), |bin| bin.join(name)));
        command.stdin(Stdio::null()).process_group(0);
        command
    }

    /// Starts a program that may stay, and reaps it once it ends.
    fn start(&self, name: &str, args: &[&OsStr]) -> std::io::Result<()> {
        let mut child = self.command(name).args(args).stdout(Stdio::null()).stderr(Stdio::null()).spawn()?;
        std::thread::spawn(move || { let _ = child.wait(); });
        Ok(())
    }
}

fn uri(path: &Path) -> String {
    path.as_os_str().as_bytes().iter().fold(String::from("file://"), |mut uri, &byte| {
        if byte.is_ascii_alphanumeric() || b"-._~/".contains(&byte) { uri.push(char::from(byte)); }
        else { uri.push_str(&format!("%{byte:02X}")); }
        uri
    })
}

#[cfg(all(test, target_os = "linux"))]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;
    use std::time::{Duration, Instant};

    /// Programs that write down what they got, in a folder of their own.
    struct Stubs(tempfile::TempDir);

    impl Stubs {
        fn new(manager: &str, names: &[(&str, u8)]) -> Self {
            let stubs = Self(tempfile::tempdir().unwrap());
            stubs.add("xdg-mime", &format!("echo {manager}"));
            for (name, exit) in names { stubs.add(name, &format!("printf '%s\\0' \"$@\" > \"$0.tmp\"\nmv \"$0.tmp\" \"$0.args\"\nexit {exit}")); }
            stubs
        }

        fn add(&self, name: &str, body: &str) {
            let program = self.0.path().join(name);
            std::fs::write(&program, format!("#!/bin/sh\n[ \"$STUB_PROBE\" ] && exit\n{body}\n")).unwrap();
            std::fs::set_permissions(&program, std::fs::Permissions::from_mode(0o700)).unwrap();
            // Another test can still hold the file open for writing between its fork and exec.
            while Command::new(&program).env("STUB_PROBE", "1").status().is_err() { std::thread::sleep(Duration::from_millis(5)); }
        }

        fn show(&self, env: &[&str], path: &Path) -> Shown {
            let var = |name: &str| env.contains(&name).then(|| OsString::from("1"));
            Desktop { var: &var, bin: Some(self.0.path()) }.reveal(path).unwrap()
        }

        /// The arguments a program got.
        fn got(&self, name: &str) -> Vec<String> {
            let (file, end) = (self.0.path().join(format!("{name}.args")), Instant::now() + Duration::from_secs(10));
            while !file.exists() {
                assert!(Instant::now() < end, "{name} did not run");
                std::thread::sleep(Duration::from_millis(5));
            }
            std::fs::read_to_string(file).unwrap().split_terminator('\0').map(str::to_owned).collect()
        }

        fn ran(&self, name: &str) -> bool { self.0.path().join(format!("{name}.args")).exists() }
    }

    const ODD: &str = "-a b'\"%20\nč.txt";

    fn file(dir: &Path) -> PathBuf {
        let file = dir.join(ODD);
        std::fs::write(&file, "x").unwrap();
        file
    }

    #[test]
    fn a_known_manager_is_started_itself_with_the_path_as_one_argument() {
        let dir = tempfile::tempdir().unwrap();
        let file = file(dir.path());
        let path = file.to_str().unwrap();
        for (manager, program, options) in [("com.thisisgm.flea.desktop", "flea", &["--gui", "--select"][..]), ("org.gnome.Nautilus.desktop", "nautilus", &["--select"]),
            ("org.kde.dolphin.desktop", "dolphin", &["--select"]), ("nemo.desktop", "nemo", &[])] {
            let stubs = Stubs::new(manager, &[(program, 0), ("busctl", 0), ("xdg-open", 0)]);
            assert_eq!(stubs.show(&["WAYLAND_DISPLAY"], &file), Shown::File);
            assert_eq!(stubs.got(program), [options, &[path]].concat());
            assert!(!stubs.ran("busctl") && !stubs.ran("xdg-open"));
        }
    }

    #[test]
    fn another_manager_is_asked_on_the_bus_and_else_its_folder_opens() {
        let dir = tempfile::tempdir().unwrap();
        let file = file(dir.path());
        let stubs = Stubs::new("thunar.desktop", &[("busctl", 0), ("xdg-open", 0)]);
        assert_eq!(stubs.show(&["DISPLAY"], &file), Shown::File);
        let got = stubs.got("busctl");
        assert_eq!(&got[5..8], ["ShowItems", "ass", "1"]);
        assert!(got[8].starts_with("file:///") && got[8].ends_with("/-a%20b%27%22%2520%0A%C4%8D.txt"), "{got:?}");
        assert_eq!((got.len(), got[9].as_str()), (10, ""));
        assert!(!stubs.ran("xdg-open"));
        // A known manager that is not there counts as another one.
        for manager in ["thunar.desktop", "nemo.desktop"] {
            let stubs = Stubs::new(manager, &[("busctl", 1), ("xdg-open", 0)]);
            assert_eq!(stubs.show(&["DISPLAY"], &file), Shown::File);
            assert_eq!(stubs.got("xdg-open"), [dir.path().to_str().unwrap()]);
        }
    }

    #[test]
    fn a_folder_opens_and_a_file_that_is_gone_opens_the_nearest_one() {
        let dir = tempfile::tempdir().unwrap();
        for (path, shown) in [(dir.path().to_owned(), Shown::File), (dir.path().join("gone/deeper.rs"), Shown::Folder(dir.path().to_owned()))] {
            let stubs = Stubs::new("com.thisisgm.flea.desktop", &[("flea", 0), ("xdg-open", 0)]);
            assert_eq!(stubs.show(&["DISPLAY"], &path), shown);
            assert_eq!(stubs.got("xdg-open"), [dir.path().to_str().unwrap()]);
            assert!(!stubs.ran("flea"));
        }
    }

    #[test]
    fn a_link_to_a_folder_is_marked_itself() {
        let dir = tempfile::tempdir().unwrap();
        let link = dir.path().join("link");
        std::os::unix::fs::symlink("/", &link).unwrap();
        let stubs = Stubs::new("com.thisisgm.flea.desktop", &[("flea", 0), ("xdg-open", 0)]);
        assert_eq!(stubs.show(&["DISPLAY"], &link), Shown::File);
        assert_eq!(stubs.got("flea"), ["--gui", "--select", link.to_str().unwrap()]);
    }

    #[test]
    fn without_a_desktop_nothing_starts() {
        let dir = tempfile::tempdir().unwrap();
        let file = file(dir.path());
        for env in [&[][..], &["DISPLAY", "SSH_CONNECTION"], &["WAYLAND_DISPLAY", "SSH_CLIENT"], &["DISPLAY", "SSH_TTY"]] {
            let stubs = Stubs::new("nemo.desktop", &[("nemo", 0)]);
            assert_eq!(stubs.show(env, &file), Shown::NoDesktop, "{env:?}");
            assert!(!stubs.ran("nemo"));
        }
    }
}
