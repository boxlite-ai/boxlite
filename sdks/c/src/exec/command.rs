use std::os::raw::{c_char, c_int};

use boxlite::BoxliteError;

use crate::util::c_str_to_string;

/// C-compatible command descriptor with all BoxCommand options.
///
/// All string fields are nullable — NULL means "use default".
/// `timeout_secs` of 0.0 means no timeout for streaming exec,
/// or the default 30.0s timeout when `CExecOptions.sync` is set.
#[repr(C)]
pub struct BoxliteCommand {
    /// Command to execute (required, must not be NULL).
    pub command: *const c_char,
    /// Array of argument strings. NULL = no args.
    pub args: *const *const c_char,
    /// Number of arguments in `args`.
    pub argc: c_int,
    /// Array of env var pairs: [key0, val0, key1, ...]. NULL = inherit env.
    pub env_pairs: *const *const c_char,
    /// Number of strings in `env_pairs`; odd trailing values are ignored.
    pub env_count: c_int,
    /// Working directory inside the container. NULL = container default.
    pub workdir: *const c_char,
    /// User spec (e.g., "nobody", "1000:1000"). NULL = container default.
    pub user: *const c_char,
    /// Timeout in seconds (0.0 = no timeout for streaming exec; default 30.0s for sync exec).
    pub timeout_secs: f64,
    /// Enable TTY mode for interactive programs.
    pub tty: c_int,
}

unsafe fn parse_c_string_array_strict(
    values: *const *const c_char,
    count: c_int,
    field: &str,
) -> Result<Vec<String>, BoxliteError> {
    if count < 0 {
        return Err(BoxliteError::InvalidArgument(format!(
            "{field} count must be non-negative"
        )));
    }
    if count > 0 && values.is_null() {
        return Err(BoxliteError::InvalidArgument(format!(
            "{field} must not be NULL when count > 0"
        )));
    }
    if count == 0 {
        return Ok(Vec::new());
    }
    let mut parsed = Vec::with_capacity(count as usize);
    unsafe {
        for idx in 0..count {
            let value_ptr = *values.add(idx as usize);
            if value_ptr.is_null() {
                return Err(BoxliteError::InvalidArgument(format!(
                    "{field}[{idx}] must not be NULL"
                )));
            }
            parsed.push(
                c_str_to_string(value_ptr)
                    .map_err(|e| BoxliteError::InvalidArgument(format!("{field}[{idx}]: {e}")))?,
            );
        }
    }
    Ok(parsed)
}

pub(super) unsafe fn parse_boxlite_command_with_name(
    cmd: &BoxliteCommand,
) -> Result<(boxlite::BoxCommand, String), BoxliteError> {
    unsafe {
        if cmd.command.is_null() {
            return Err(crate::error::null_pointer_error("cmd->command"));
        }
        let cmd_str = c_str_to_string(cmd.command)
            .map_err(|e| BoxliteError::InvalidArgument(format!("command: {e}")))?;
        let args = parse_c_string_array_strict(cmd.args, cmd.argc, "args")?;
        let mut box_cmd = boxlite::BoxCommand::new(cmd_str.clone()).args(args);

        if cmd.env_count < 0 {
            return Err(BoxliteError::InvalidArgument(
                "env_count must be non-negative".to_string(),
            ));
        }
        if cmd.env_count > 0 && cmd.env_pairs.is_null() {
            return Err(BoxliteError::InvalidArgument(
                "env_pairs must not be NULL when env_count > 0".to_string(),
            ));
        }
        let even_env_count = cmd.env_count - (cmd.env_count % 2);
        let env_pairs = parse_c_string_array_strict(cmd.env_pairs, even_env_count, "env_pairs")?;
        for pair in env_pairs.chunks(2) {
            if let [key, value] = pair {
                box_cmd = box_cmd.env(key.clone(), value.clone());
            }
        }

        if !cmd.workdir.is_null() {
            let workdir = c_str_to_string(cmd.workdir)
                .map_err(|e| BoxliteError::InvalidArgument(format!("workdir: {e}")))?;
            box_cmd = box_cmd.working_dir(workdir);
        }

        if !cmd.user.is_null() {
            let user = c_str_to_string(cmd.user)
                .map_err(|e| BoxliteError::InvalidArgument(format!("user: {e}")))?;
            box_cmd = box_cmd.user(user);
        }

        if cmd.timeout_secs != 0.0 {
            box_cmd = box_cmd.timeout_seconds(cmd.timeout_secs)?;
        }

        if cmd.tty != 0 {
            box_cmd = box_cmd.tty(true);
        }

        Ok((box_cmd, cmd_str))
    }
}

/// Options for `boxlite_box_exec_with_options`. Zero-initialize it; all zeroes
/// mean streaming, as with `boxlite_box_exec`.
#[repr(C)]
pub struct CExecOptions {
    /// Non-zero runs the command to completion with stdin at EOF and delivers
    /// one result through `boxlite_execution_on_result`. The command must not
    /// set `tty`.
    pub sync: c_int,
    /// Capture limit in bytes for each output stream, 1024 to 10485760. 0 means
    /// 1 MiB. Must be 0 unless `sync` is set.
    pub max_output_bytes: usize,
}

/// A validated command, split by how it runs.
#[derive(Debug)]
pub(super) enum ParsedCommand {
    Streaming(boxlite::BoxCommand),
    Sync(boxlite::SyncCommand),
}

pub(super) unsafe fn parse_boxlite_command(
    cmd: &BoxliteCommand,
    options: Option<&CExecOptions>,
) -> Result<ParsedCommand, BoxliteError> {
    let (box_cmd, name) = unsafe { parse_boxlite_command_with_name(cmd) }?;
    let limit = options
        .map(|options| options.max_output_bytes)
        .filter(|limit| *limit != 0);
    if !options.is_some_and(|options| options.sync != 0) {
        if limit.is_some() {
            return Err(BoxliteError::InvalidArgument(
                "max_output_bytes requires sync".to_string(),
            ));
        }
        return Ok(ParsedCommand::Streaming(box_cmd));
    }
    let timeout = (cmd.timeout_secs != 0.0).then_some(cmd.timeout_secs);
    boxlite::validate_sync_exec(&name, cmd.tty != 0, timeout, limit)?;
    let mut sync_cmd = box_cmd.sync();
    if let Some(limit) = limit {
        sync_cmd = sync_cmd.max_output_bytes(limit);
    }
    Ok(ParsedCommand::Sync(sync_cmd))
}

#[cfg(test)]
mod tests {
    use std::ffi::CString;
    use std::ptr;

    use super::*;

    #[test]
    fn parse_boxlite_command_rejects_invalid_timeout_secs() {
        let command = CString::new("true").expect("command cstring");

        for timeout_secs in [-1.0, f64::NAN, f64::INFINITY] {
            let cmd = BoxliteCommand {
                command: command.as_ptr(),
                args: ptr::null(),
                argc: 0,
                env_pairs: ptr::null(),
                env_count: 0,
                workdir: ptr::null(),
                user: ptr::null(),
                timeout_secs,
                tty: 0,
            };

            let err = unsafe { parse_boxlite_command(&cmd, None) }
                .expect_err("invalid timeout should fail");
            assert!(
                matches!(err, BoxliteError::InvalidArgument(ref msg) if msg.contains("timeout_seconds")),
                "unexpected error for {timeout_secs:?}: {err}"
            );
        }
    }

    #[test]
    fn parse_boxlite_command_rejects_invalid_utf8_in_args_and_env() {
        let command = CString::new("true").expect("command cstring");
        let invalid_utf8: [u8; 2] = [0xff, 0x00];
        let valid_key = CString::new("A").expect("key cstring");
        let valid_b = CString::new("B").expect("key b cstring");
        let valid_ok = CString::new("ok").expect("val cstring");

        // Invalid UTF-8 in args must return InvalidArgument instead of being dropped.
        let bad_args = [invalid_utf8.as_ptr().cast::<c_char>()];
        let cmd_bad_arg = BoxliteCommand {
            command: command.as_ptr(),
            args: bad_args.as_ptr(),
            argc: 1,
            env_pairs: ptr::null(),
            env_count: 0,
            workdir: ptr::null(),
            user: ptr::null(),
            timeout_secs: 0.0,
            tty: 0,
        };
        let err = unsafe { parse_boxlite_command(&cmd_bad_arg, None) }
            .expect_err("invalid UTF-8 arg should fail");
        assert!(matches!(err, BoxliteError::InvalidArgument(_)));

        // Invalid UTF-8 in env_pairs must return InvalidArgument instead of shifting pairs.
        let bad_env = [
            valid_key.as_ptr(),
            invalid_utf8.as_ptr().cast::<c_char>(),
            valid_b.as_ptr(),
            valid_ok.as_ptr(),
        ];
        let cmd_bad_env = BoxliteCommand {
            command: command.as_ptr(),
            args: ptr::null(),
            argc: 0,
            env_pairs: bad_env.as_ptr(),
            env_count: 4,
            workdir: ptr::null(),
            user: ptr::null(),
            timeout_secs: 0.0,
            tty: 0,
        };
        let err = unsafe { parse_boxlite_command(&cmd_bad_env, None) }
            .expect_err("invalid UTF-8 env should fail");
        assert!(matches!(err, BoxliteError::InvalidArgument(_)));
    }

    #[test]
    fn parse_boxlite_command_rejects_invalid_utf8_in_command_workdir_and_user() {
        let valid_cmd = CString::new("true").expect("command cstring");
        let invalid_utf8: [u8; 2] = [0xff, 0x00];
        let invalid_ptr = invalid_utf8.as_ptr().cast::<c_char>();

        let cmd_bad_command = BoxliteCommand {
            command: invalid_ptr,
            args: ptr::null(),
            argc: 0,
            env_pairs: ptr::null(),
            env_count: 0,
            workdir: ptr::null(),
            user: ptr::null(),
            timeout_secs: 0.0,
            tty: 0,
        };
        let err = unsafe { parse_boxlite_command(&cmd_bad_command, None) }
            .expect_err("invalid UTF-8 command should fail");
        assert!(matches!(err, BoxliteError::InvalidArgument(_)));

        let cmd_bad_workdir = BoxliteCommand {
            command: valid_cmd.as_ptr(),
            args: ptr::null(),
            argc: 0,
            env_pairs: ptr::null(),
            env_count: 0,
            workdir: invalid_ptr,
            user: ptr::null(),
            timeout_secs: 0.0,
            tty: 0,
        };
        let err = unsafe { parse_boxlite_command(&cmd_bad_workdir, None) }
            .expect_err("invalid UTF-8 workdir should fail");
        assert!(matches!(err, BoxliteError::InvalidArgument(_)));

        let cmd_bad_user = BoxliteCommand {
            command: valid_cmd.as_ptr(),
            args: ptr::null(),
            argc: 0,
            env_pairs: ptr::null(),
            env_count: 0,
            workdir: ptr::null(),
            user: invalid_ptr,
            timeout_secs: 0.0,
            tty: 0,
        };
        let err = unsafe { parse_boxlite_command(&cmd_bad_user, None) }
            .expect_err("invalid UTF-8 user should fail");
        assert!(matches!(err, BoxliteError::InvalidArgument(_)));
    }

    #[test]
    fn parse_boxlite_command_rejects_negative_and_null_nonempty_arrays() {
        let valid_cmd = CString::new("true").expect("command cstring");

        // args == NULL && argc > 0
        let cmd_null_args = BoxliteCommand {
            command: valid_cmd.as_ptr(),
            args: ptr::null(),
            argc: 1,
            env_pairs: ptr::null(),
            env_count: 0,
            workdir: ptr::null(),
            user: ptr::null(),
            timeout_secs: 0.0,
            tty: 0,
        };
        let err = unsafe { parse_boxlite_command(&cmd_null_args, None) }
            .expect_err("null args with positive argc should fail");
        assert!(matches!(err, BoxliteError::InvalidArgument(_)));

        // argc < 0
        let cmd_neg_argc = BoxliteCommand {
            command: valid_cmd.as_ptr(),
            args: ptr::null(),
            argc: -1,
            env_pairs: ptr::null(),
            env_count: 0,
            workdir: ptr::null(),
            user: ptr::null(),
            timeout_secs: 0.0,
            tty: 0,
        };
        let err = unsafe { parse_boxlite_command(&cmd_neg_argc, None) }
            .expect_err("negative argc should fail");
        assert!(matches!(err, BoxliteError::InvalidArgument(_)));

        // env_pairs == NULL && env_count > 0
        let cmd_null_env = BoxliteCommand {
            command: valid_cmd.as_ptr(),
            args: ptr::null(),
            argc: 0,
            env_pairs: ptr::null(),
            env_count: 2,
            workdir: ptr::null(),
            user: ptr::null(),
            timeout_secs: 0.0,
            tty: 0,
        };
        let err = unsafe { parse_boxlite_command(&cmd_null_env, None) }
            .expect_err("null env_pairs with positive env_count should fail");
        assert!(matches!(err, BoxliteError::InvalidArgument(_)));

        // env_count < 0
        let cmd_neg_env = BoxliteCommand {
            command: valid_cmd.as_ptr(),
            args: ptr::null(),
            argc: 0,
            env_pairs: ptr::null(),
            env_count: -1,
            workdir: ptr::null(),
            user: ptr::null(),
            timeout_secs: 0.0,
            tty: 0,
        };
        let err = unsafe { parse_boxlite_command(&cmd_neg_env, None) }
            .expect_err("negative env_count should fail");
        assert!(matches!(err, BoxliteError::InvalidArgument(_)));

        // Odd env_count ignores trailing dangling item.
        let key = CString::new("K").unwrap();
        let val = CString::new("V").unwrap();
        let dangling = CString::new("DANGLING").unwrap();
        let odd_env = [key.as_ptr(), val.as_ptr(), dangling.as_ptr()];
        let cmd_odd_env = BoxliteCommand {
            command: valid_cmd.as_ptr(),
            args: ptr::null(),
            argc: 0,
            env_pairs: odd_env.as_ptr(),
            env_count: 3,
            workdir: ptr::null(),
            user: ptr::null(),
            timeout_secs: 0.0,
            tty: 0,
        };
        unsafe { parse_boxlite_command(&cmd_odd_env, None) }.expect("odd env_count should succeed");
    }

    #[test]
    fn parse_boxlite_command_selects_the_mode_from_options() {
        let name = CString::new("echo").expect("command cstring");
        let empty = CString::new("").expect("empty cstring");
        let base = || BoxliteCommand {
            command: name.as_ptr(),
            args: ptr::null(),
            argc: 0,
            env_pairs: ptr::null(),
            env_count: 0,
            workdir: ptr::null(),
            user: ptr::null(),
            timeout_secs: 0.0,
            tty: 0,
        };
        let parse = |cmd: BoxliteCommand, sync, max_output_bytes| unsafe {
            parse_boxlite_command(
                &cmd,
                Some(&CExecOptions {
                    sync,
                    max_output_bytes,
                }),
            )
        };

        assert!(matches!(
            unsafe { parse_boxlite_command(&base(), None) },
            Ok(ParsedCommand::Streaming(_))
        ));
        assert!(matches!(
            parse(base(), 0, 0),
            Ok(ParsedCommand::Streaming(_))
        ));
        for limit in [0, 1024, 4096, 10 * 1024 * 1024] {
            assert!(matches!(
                parse(base(), 1, limit),
                Ok(ParsedCommand::Sync(_))
            ));
        }

        let with_timeout = |timeout_secs| BoxliteCommand {
            timeout_secs,
            ..base()
        };
        let with_command = |command| BoxliteCommand { command, ..base() };
        for (cmd, sync, limit, reason) in [
            (base(), 0, 4096, "limit without sync"),
            (BoxliteCommand { tty: 1, ..base() }, 1, 0, "tty"),
            (with_timeout(0.05), 1, 0, "timeout below 0.1"),
            (with_timeout(301.0), 1, 0, "timeout above 300"),
            (base(), 1, 1023, "limit below 1 KiB"),
            (base(), 1, 10 * 1024 * 1024 + 1, "limit above 10 MiB"),
            (with_command(empty.as_ptr()), 1, 0, "empty command"),
            (with_command(ptr::null()), 1, 0, "NULL command"),
        ] {
            assert!(
                matches!(
                    parse(cmd, sync, limit),
                    Err(BoxliteError::InvalidArgument(_))
                ),
                "{reason} must be rejected"
            );
        }
    }
}
