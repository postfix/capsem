//! What the VM process and the service agree on about mounted host folders.

use std::fmt::Display;

fn prefix(generation: impl Display) -> String {
    format!("mount identity changed generation={generation} index=")
}

/// The error a VM process ends with when it cannot mount folder `index` as the
/// one the service checked. `generation` is the one the process was started
/// with, so a line of an earlier start is never taken for this one.
pub fn identity_error(generation: impl Display, index: u8) -> String {
    format!("{}{index}", prefix(generation))
}

/// The mount that [`identity_error`] of this start names anywhere in `log`.
pub fn identity_error_index(log: &str, generation: impl Display) -> Option<u8> {
    let prefix = prefix(generation);
    log.lines().find_map(|line| {
        let after = &line[line.find(&prefix)? + prefix.len()..];
        let digits = after.len() - after.trim_start_matches(|byte: char| byte.is_ascii_digit()).len();
        after[..digits].parse().ok()
    })
}

#[cfg(test)]
mod tests;
