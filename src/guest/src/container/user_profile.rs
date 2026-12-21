//! Container user profile resolution for login-style sessions.

use boxlite_shared::errors::{BoxliteError, BoxliteResult};
use nix::unistd::{Uid, User};
use std::fs::OpenOptions;
use std::io::{BufRead, BufReader, Read};
use std::os::unix::fs::OpenOptionsExt;
use std::path::Path;

/// OpenSSH substitutes `_PATH_BSHELL` when a passwd entry carries no shell
/// (`session.c`, `do_child`); this is that path on Linux.
const DEFAULT_SHELL: &str = "/bin/sh";
const DEFAULT_HOME: &str = "/";
const MAX_PASSWD_BYTES: u64 = 1024 * 1024;

#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct SessionProfile {
    pub(crate) name: String,
    pub(crate) home_dir: String,
    pub(crate) login_shell: String,
}

/// Resolve the execution UID inside the container's mount namespace.
pub(crate) fn session_profile() -> BoxliteResult<SessionProfile> {
    let uid = Uid::effective();
    let user = User::from_uid(uid).map_err(|error| {
        BoxliteError::Execution(format!(
            "failed to resolve SSH execution UID {uid}: {error}"
        ))
    })?;
    Ok(profile_from_passwd(uid.as_raw(), user.as_ref()))
}

/// Resolve the home directory for `uid` from a passwd file, falling back to `/`.
pub(crate) fn home_dir_from_passwd(passwd_path: &Path, uid: u32) -> String {
    home_dir_from_passwd_with_limit(passwd_path, uid, MAX_PASSWD_BYTES)
}

fn home_dir_from_passwd_with_limit(passwd_path: &Path, uid: u32, max_bytes: u64) -> String {
    let Ok(file) = OpenOptions::new()
        .read(true)
        .custom_flags(nix::libc::O_NONBLOCK | nix::libc::O_CLOEXEC)
        .open(passwd_path)
    else {
        return DEFAULT_HOME.to_string();
    };
    let Ok(meta) = file.metadata() else {
        return DEFAULT_HOME.to_string();
    };
    if !meta.file_type().is_file() {
        return DEFAULT_HOME.to_string();
    }
    // Read one byte past `max_bytes` so a real EOF at the exact limit stays distinguishable
    // from a line truncated by the cap.
    let mut reader = BufReader::new(file.take(max_bytes.saturating_add(1)));
    let mut line = Vec::new();
    loop {
        line.clear();
        match reader.read_until(b'\n', &mut line) {
            Ok(0) => return DEFAULT_HOME.to_string(),
            Ok(_) => {}
            Err(_) => return DEFAULT_HOME.to_string(),
        }
        if !line.ends_with(b"\n") && reader.get_ref().limit() == 0 {
            return DEFAULT_HOME.to_string();
        }
        let trimmed = line.strip_suffix(b"\n").unwrap_or(&line);
        let trimmed = trimmed.strip_suffix(b"\r").unwrap_or(trimmed);
        if trimmed.is_empty() || trimmed.starts_with(b"#") {
            continue;
        }
        let fields: Vec<&[u8]> = trimmed.splitn(7, |&b| b == b':').collect();
        if fields.len() < 6 {
            continue;
        }
        let Some(entry_uid) = std::str::from_utf8(fields[2])
            .ok()
            .and_then(|s| s.parse::<u32>().ok())
        else {
            continue;
        };
        if entry_uid == uid {
            return std::str::from_utf8(fields[5])
                .ok()
                .filter(|home| !home.is_empty() && !home.contains('\0'))
                .unwrap_or(DEFAULT_HOME)
                .to_string();
        }
    }
}

fn profile_from_passwd(uid: u32, user: Option<&User>) -> SessionProfile {
    SessionProfile {
        name: user
            .map(|user| user.name.clone())
            .unwrap_or_else(|| uid.to_string()),
        home_dir: non_empty(user.and_then(|user| user.dir.to_str()))
            .unwrap_or(DEFAULT_HOME)
            .to_string(),
        login_shell: non_empty(user.and_then(|user| user.shell.to_str()))
            .unwrap_or(DEFAULT_SHELL)
            .to_string(),
    }
}

fn non_empty(field: Option<&str>) -> Option<&str> {
    field.filter(|value| !value.is_empty())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    fn write_passwd(dir: &tempfile::TempDir, content: &[u8]) -> std::path::PathBuf {
        let path = dir.path().join("passwd");
        fs::write(&path, content).unwrap();
        path
    }

    fn user(dir: &str, shell: &str) -> User {
        User {
            name: "app".into(),
            passwd: Default::default(),
            uid: Uid::from_raw(12345),
            gid: nix::unistd::Gid::from_raw(12346),
            gecos: Default::default(),
            dir: dir.into(),
            shell: shell.into(),
        }
    }

    #[test]
    fn configured_passwd_fields_are_used_verbatim() {
        assert_eq!(
            profile_from_passwd(12345, Some(&user("/home/app", "/opt/bin/zsh"))),
            SessionProfile {
                name: "app".into(),
                home_dir: "/home/app".into(),
                login_shell: "/opt/bin/zsh".into(),
            }
        );
    }

    #[test]
    fn a_missing_shell_is_not_substituted() {
        assert_eq!(
            profile_from_passwd(12345, Some(&user("/home/app", "/does/not/exist"))).login_shell,
            "/does/not/exist"
        );
    }

    #[test]
    fn empty_passwd_fields_fall_back() {
        let profile = profile_from_passwd(12345, Some(&user("", "")));
        assert_eq!(profile.name, "app");
        assert_eq!(profile.home_dir, "/");
        assert_eq!(profile.login_shell, "/bin/sh");
    }

    #[test]
    fn an_absent_passwd_entry_falls_back_to_numeric_uid() {
        assert_eq!(
            profile_from_passwd(12345, None),
            SessionProfile {
                name: "12345".into(),
                home_dir: "/".into(),
                login_shell: "/bin/sh".into(),
            }
        );
    }

    #[test]
    fn the_passwd_database_yields_absolute_paths() {
        let profile = session_profile().unwrap();
        assert!(Path::new(&profile.home_dir).is_absolute());
        assert!(Path::new(&profile.login_shell).is_absolute());
    }

    #[test]
    fn home_dir_resolves_root_and_non_root_users() {
        let dir = tempfile::tempdir().unwrap();
        let passwd = write_passwd(
            &dir,
            b"root:x:0:0:root:/root:/bin/sh\r\napp:x:1000:1000::/home/app:/bin/bash\n",
        );
        assert_eq!(home_dir_from_passwd(&passwd, 0), "/root");
        assert_eq!(home_dir_from_passwd(&passwd, 1000), "/home/app");
    }

    #[test]
    fn home_dir_falls_back_on_missing_uid_file_or_empty_field() {
        let dir = tempfile::tempdir().unwrap();
        let missing = dir.path().join("missing");
        assert_eq!(home_dir_from_passwd(&missing, 0), "/");

        let passwd = write_passwd(&dir, b"empty:x:1001:1001:::/bin/sh\n");
        assert_eq!(home_dir_from_passwd(&passwd, 1001), "/");
        assert_eq!(home_dir_from_passwd(&passwd, 9999), "/");
    }

    #[test]
    fn home_dir_skips_comments_empty_malformed_and_non_utf8_other_lines() {
        let dir = tempfile::tempdir().unwrap();
        let passwd = write_passwd(
            &dir,
            b"\n# comment:x:1000:1000::/bad:/bin/sh\n\
              short:x:1000:1000:\n\
              baduid:x:notnum:1000::/bad:/bin/sh\n\
              other:x:500:500:\xff\xfe:/home/other:/bin/sh\n\
              app:x:1000:1000:\xff:/home/app\n",
        );
        assert_eq!(home_dir_from_passwd(&passwd, 1000), "/home/app");
    }

    #[test]
    fn home_dir_uses_first_matching_uid_entry() {
        let dir = tempfile::tempdir().unwrap();
        let passwd = write_passwd(
            &dir,
            b"first:x:1000:1000::/home/first:/bin/sh\n\
              second:x:1000:1000::/home/second:/bin/sh\n\
              emptyfirst:x:1001:1001:::/bin/sh\n\
              validsecond:x:1001:1001::/home/second:/bin/sh\n",
        );
        assert_eq!(home_dir_from_passwd(&passwd, 1000), "/home/first");
        assert_eq!(home_dir_from_passwd(&passwd, 1001), "/");
    }

    #[test]
    fn home_dir_falls_back_on_nul_or_non_utf8_home() {
        let dir = tempfile::tempdir().unwrap();
        let passwd = write_passwd(
            &dir,
            b"nulhome:x:1000:1000::/home/a\x00b:/bin/sh\n\
              badutf8:x:1001:1001::/home/\xff:/bin/sh\n",
        );
        assert_eq!(home_dir_from_passwd(&passwd, 1000), "/");
        assert_eq!(home_dir_from_passwd(&passwd, 1001), "/");
    }

    #[test]
    fn home_dir_falls_back_on_fifo_and_symlink_to_fifo() {
        let dir = tempfile::tempdir().unwrap();
        let fifo = dir.path().join("passwd.fifo");
        nix::unistd::mkfifo(
            &fifo,
            nix::sys::stat::Mode::S_IRUSR | nix::sys::stat::Mode::S_IWUSR,
        )
        .unwrap();
        assert_eq!(home_dir_from_passwd(&fifo, 0), "/");

        let link = dir.path().join("passwd.link");
        std::os::unix::fs::symlink(&fifo, &link).unwrap();
        assert_eq!(home_dir_from_passwd(&link, 0), "/");
    }

    #[test]
    fn home_dir_follows_symlink_to_regular_file() {
        let dir = tempfile::tempdir().unwrap();
        let passwd = write_passwd(&dir, b"app:x:1000:1000::/home/app:/bin/sh\n");
        let link = dir.path().join("passwd.link");
        std::os::unix::fs::symlink(&passwd, &link).unwrap();
        assert_eq!(home_dir_from_passwd(&link, 1000), "/home/app");
    }

    #[test]
    fn home_dir_falls_back_on_directory() {
        let dir = tempfile::tempdir().unwrap();
        assert_eq!(home_dir_from_passwd(dir.path(), 0), "/");
    }

    #[test]
    fn home_dir_handles_read_limit_and_truncation_boundary() {
        let dir = tempfile::tempdir().unwrap();

        let exact = b"app:x:1000:1000::/home/app";
        let passwd = write_passwd(&dir, exact);
        assert_eq!(
            home_dir_from_passwd_with_limit(&passwd, 1000, exact.len() as u64),
            "/home/app"
        );

        let truncated = b"app:x:1000:1000::/home/app-secret";
        let passwd = write_passwd(&dir, truncated);
        assert_eq!(
            home_dir_from_passwd_with_limit(&passwd, 1000, (exact.len() - 1) as u64),
            "/"
        );

        let multi = b"other:x:1:1::/other:/bin/sh\napp:x:1000:1000::/home/app-secret";
        let passwd = write_passwd(&dir, multi);
        let first_len = b"other:x:1:1::/other:/bin/sh\n".len();
        assert_eq!(
            home_dir_from_passwd_with_limit(&passwd, 1000, (first_len + exact.len() - 1) as u64),
            "/"
        );

        let mut oversized = vec![b'#'; MAX_PASSWD_BYTES as usize + 1];
        oversized.extend_from_slice(b"\napp:x:1000:1000::/home/app:/bin/sh\n");
        let passwd = write_passwd(&dir, &oversized);
        assert_eq!(home_dir_from_passwd(&passwd, 1000), "/");
    }
}
