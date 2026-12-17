//! A temporary repository and helpers for running `butter` in it.

#![allow(dead_code)]

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Output;

use assert_cmd::Command;

pub struct TestRepo {
    _dir: tempfile::TempDir,
    pub root: PathBuf,
    /// The home directory butter sees, which holds the workspaces folder.
    pub home: PathBuf,
    config_home: PathBuf,
}

impl TestRepo {
    /// A directory with a user config but no repository yet.
    pub fn empty() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("repo");
        let config_home = dir.path().join("config");
        let home = dir.path().join("home");
        fs::create_dir_all(&root).unwrap();
        fs::create_dir_all(&home).unwrap();
        fs::create_dir_all(config_home.join("butter")).unwrap();
        fs::write(
            config_home.join("butter/butter.toml"),
            "[user]\nname = \"Test User\"\nemail = \"test@example.com\"\n",
        )
        .unwrap();
        Self {
            _dir: dir,
            root,
            home,
            config_home,
        }
    }

    /// An initialized repository.
    pub fn new() -> Self {
        let repo = Self::empty();
        repo.butter(&["init"]);
        repo
    }

    /// Runs butter in `dir` instead of the repository root.
    pub fn butter_in(&self, dir: &Path, args: &[&str]) -> String {
        let mut command = self.std_command(args);
        command.current_dir(dir);
        let output = command.output().unwrap();
        assert!(
            output.status.success(),
            "butter {args:?} in {} failed:\n{}",
            dir.display(),
            String::from_utf8_lossy(&output.stderr)
        );
        String::from_utf8(output.stdout).unwrap()
    }

    pub fn command(&self, args: &[&str]) -> Command {
        Command::from_std(self.std_command(args))
    }

    /// A command to spawn and control directly, such as to kill it.
    pub fn std_command(&self, args: &[&str]) -> std::process::Command {
        let mut command = std::process::Command::new(assert_cmd::cargo::cargo_bin!("butter"));
        command
            .args(args)
            .current_dir(&self.root)
            .env("XDG_CONFIG_HOME", &self.config_home)
            .env("HOME", &self.home);
        command
    }

    /// Runs butter and returns its standard output, failing the test if the
    /// command fails.
    pub fn butter(&self, args: &[&str]) -> String {
        let output = self.command(args).output().unwrap();
        assert!(
            output.status.success(),
            "butter {args:?} failed:\n{}",
            String::from_utf8_lossy(&output.stderr)
        );
        String::from_utf8(output.stdout).unwrap()
    }

    /// Runs butter, expecting it to fail, and returns its error output.
    pub fn butter_fails(&self, args: &[&str]) -> String {
        let output: Output = self.command(args).output().unwrap();
        assert!(!output.status.success(), "butter {args:?} succeeded");
        String::from_utf8(output.stderr).unwrap()
    }

    /// The global config file butter reads.
    pub fn global_config(&self) -> PathBuf {
        self.config_home.join("butter/butter.toml")
    }

    /// Adds `text` to the global config file.
    pub fn add_global_config(&self, text: &str) {
        let path = self.config_home.join("butter/butter.toml");
        let mut config = fs::read_to_string(&path).unwrap();
        config.push_str(text);
        fs::write(path, config).unwrap();
    }

    pub fn write(&self, path: &str, contents: &str) {
        let path = self.root.join(path);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, contents).unwrap();
    }

    pub fn read(&self, path: &str) -> String {
        fs::read_to_string(self.root.join(path)).unwrap()
    }

    pub fn exists(&self, path: &str) -> bool {
        Path::exists(&self.root.join(path))
    }
}
