//! `--mount HOST:GUEST[:ro]`: a host folder shared with a new VM.

use std::path::Path;

use capsem_api::HostMount;

const FORM: &str = "expects HOST:GUEST or HOST:GUEST:ro";

/// The clap value parser of `--mount`.
pub(crate) fn mount_value(value: &str) -> Result<HostMount, String> {
    let home = std::env::var_os("HOME").map(std::path::PathBuf::from);
    parse(value, home.as_deref())
}

/// Split a `--mount` value and make its host side absolute, as a shell would
/// read it: `~` is `home` and a relative path starts at the working directory.
/// The service decides which folders and targets are accepted.
pub(crate) fn parse(value: &str, home: Option<&Path>) -> Result<HostMount, String> {
    let (value, read_only) = match value.strip_suffix(":ro") {
        Some(rest) => (rest, true),
        None => (value, false),
    };
    // The last colon: a target cannot hold one, a host folder can.
    let (host, target) = value.rsplit_once(':').ok_or(FORM)?;
    if host.is_empty() || target.is_empty() {
        return Err(FORM.to_owned());
    }
    if !target.starts_with('/') {
        return Err(format!("{FORM}: GUEST must be an absolute path, not {target:?}"));
    }
    Ok(HostMount {
        source: host_path(host, home)?,
        target: target.to_owned(),
        read_only,
    })
}

/// `host` as the absolute path the service is sent. It is refused rather than
/// altered, because an altered path could name another folder.
fn host_path(host: &str, home: Option<&Path>) -> Result<String, String> {
    let below_home = match host.strip_prefix('~') {
        Some("") => Some(""),
        Some(rest) => rest.strip_prefix('/'),
        None => None,
    };
    let path = match below_home {
        Some(rest) => {
            let home = home.ok_or("`~` needs HOME to be set")?;
            if rest.is_empty() {
                home.to_path_buf()
            } else {
                home.join(rest)
            }
        }
        None if host.starts_with('/') => return Ok(host.to_owned()),
        None => std::path::PathBuf::from(host),
    };
    // `absolute` drops `.` and keeps `..`, which only the service can resolve
    // once it has followed the links before it.
    std::path::absolute(path)
        .map_err(|error| format!("cannot make {host:?} absolute: {error}"))?
        .into_os_string()
        .into_string()
        .map_err(|path| format!("{path:?} is not UTF-8"))
}

#[cfg(test)]
mod tests;
