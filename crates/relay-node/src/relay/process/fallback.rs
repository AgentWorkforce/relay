//! Fallback `ProcessTable` implementation for platforms without Linux, macOS,
//! or Windows inspection support.

use super::{CommandLine, ProcessInfo, ProcessTable, StartClock, SystemProcesses};
use std::path::{Path, PathBuf};

impl ProcessTable for SystemProcesses {
    fn process(&self, _: i32) -> Option<ProcessInfo> {
        None
    }
    fn all_pids(&self) -> Vec<i32> {
        Vec::new()
    }
    fn executable(&self, _: i32) -> Option<PathBuf> {
        None
    }
    fn is_trusted_codex(&self, _: &Path) -> bool {
        false
    }
    fn command_line(&self, _: i32) -> CommandLine {
        CommandLine::default()
    }
    fn open_files(&self, _: i32) -> Vec<PathBuf> {
        Vec::new()
    }
    fn cwd(&self, _: i32) -> Option<PathBuf> {
        None
    }
    fn has_terminal(&self, _: i32) -> bool {
        false
    }
    fn start_clock(&self) -> StartClock {
        StartClock::Ticks
    }
}
