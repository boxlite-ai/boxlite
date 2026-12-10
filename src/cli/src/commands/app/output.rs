//! Mask credentials on the App CLI's text streams, including streamed logs and errors.

use std::{borrow::Cow, fmt, sync::LazyLock};

use regex::{Captures, Regex};

pub(super) fn redact(args: fmt::Arguments<'_>) -> String {
    static TOKENS: LazyLock<[Regex; 3]> = LazyLock::new(|| {
        [
            Regex::new(r"(?-u:\b)([a-z][a-z0-9]{1,15}_(?:live|test|svc)_)[A-Za-z0-9]{6,}").unwrap(),
            Regex::new(r"(bxl_app_)[A-Za-z2-7]{6,}").unwrap(),
            Regex::new(r"(bxt_)[A-Za-z2-7]{6,}").unwrap(),
        ]
    });
    static DATABASE: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r#"(?-u:\b)((?i:postgres(?:ql)?://)[^:@\s/'"]+):[^@\s'"]+@"#).unwrap()
    });
    let mut text = args.to_string();
    for token in TOKENS.iter() {
        if let Cow::Owned(masked) = token.replace_all(&text, |caps: &Captures<'_>| {
            let value = caps.get(0).unwrap().as_str();
            format!("{}…{}", &caps[1], &value[value.len() - 4..])
        }) {
            text = masked;
        }
    }
    if let Cow::Owned(masked) = DATABASE.replace_all(&text, "${1}:****@") {
        text = masked;
    }
    text
}

// Keep the standard formatting syntax throughout the App subtree. Commands that
// return a file or proxy a socket use their byte writers directly.
macro_rules! println {
    () => { ::std::println!() };
    ($($arg:tt)+) => {
        ::std::println!("{}", $crate::commands::app::output::redact(format_args!($($arg)+)))
    };
}
macro_rules! eprintln {
    ($($arg:tt)+) => {
        ::std::eprintln!("{}", $crate::commands::app::output::redact(format_args!($($arg)+)))
    };
}
macro_rules! eprint {
    ($($arg:tt)+) => {
        ::std::eprint!("{}", $crate::commands::app::output::redact(format_args!($($arg)+)))
    };
}
