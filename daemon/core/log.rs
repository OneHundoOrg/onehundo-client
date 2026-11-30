//! Diagnostics that can never take the process down.
//!
//! `eprintln!` and `println!` panic when the write fails, and it does fail once whatever was
//! reading our output is gone: an AppImage manager or launcher that started the app with piped
//! output and was then closed (EPIPE), or a closed terminal (EIO). The panic message goes to the
//! same dead pipe, so the app just vanishes. Library code logs through `log_line!` / `out_line!`
//! instead; clippy's `print_stderr` / `print_stdout` are denied in `src/lib.rs`.

use std::fmt::Arguments;
use std::io::Write;

/// One line to `out`; a failed write is dropped.
pub fn write_line(out: &mut impl Write, line: Arguments<'_>) {
    let _ = out.write_fmt(format_args!("{}\n", line));
    let _ = out.flush();
}

/// `eprintln!` that ignores a failed write.
#[macro_export]
macro_rules! log_line {
    ($($arg:tt)*) => {
        $crate::core::log::write_line(&mut ::std::io::stderr(), format_args!($($arg)*))
    };
}

/// `println!` that ignores a failed write.
#[macro_export]
macro_rules! out_line {
    ($($arg:tt)*) => {
        $crate::core::log::write_line(&mut ::std::io::stdout(), format_args!($($arg)*))
    };
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{Error, ErrorKind, Result};

    struct DeadPipe;

    impl Write for DeadPipe {
        fn write(&mut self, _: &[u8]) -> Result<usize> {
            Err(Error::from(ErrorKind::BrokenPipe))
        }

        fn flush(&mut self) -> Result<()> {
            Err(Error::from(ErrorKind::BrokenPipe))
        }
    }

    #[test]
    fn a_failed_write_is_dropped() {
        write_line(&mut DeadPipe, format_args!("nobody reads this"));
    }

    #[test]
    fn a_line_is_written_whole() {
        let mut out = Vec::new();
        write_line(&mut out, format_args!("[onehundo] {}", "ready"));
        assert_eq!(out, b"[onehundo] ready\n");
    }
}
