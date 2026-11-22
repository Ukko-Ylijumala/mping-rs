// Copyright (c) 2025-2026 Mikko Tanner. All rights reserved.
// Licensed under the MIT License or the Apache License, Version 2.0.
// SPDX-License-Identifier: MIT OR Apache-2.0

/*!
In-app logging. The buffer is minitui's [LogBuffer], which mping's own
`MessageBuffer` was merged into: a bounded ring of recent messages with
syslog-style levels, echoed to stderr while the TUI isn't up and shown in
the log popup (F12) while it is.

What stays here is how the app's buffer is built ([new_buffer]) and the
[Logger] trait, through which the parsing / resolving helpers log without
naming the buffer type.
*/

pub use minitui::{LogBuffer, LogLevel};

use minitui::Echo;

/// Messages kept for the log popup.
const LOG_CAPACITY: usize = 1024;

/* ---------------------------------- */

// Function name => LogBuffer method mapper ("crit" is spelled out there).
#[rustfmt::skip]
macro_rules! level_method {
    (crit)   => { LogBuffer::critical };
    (error)  => { LogBuffer::error };
    (warn)   => { LogBuffer::warn };
    (notice) => { LogBuffer::notice };
    (info)   => { LogBuffer::info };
    (debug)  => { LogBuffer::debug };
    (trace)  => { LogBuffer::trace };
}

/// Template for [Logger] trait method blueprints.
macro_rules! gen_level_methods_trait {
    ($($fn:ident),+ $(,)?) => (
        $(
            /// Log a message at the level the method is named for.
            fn $fn<S: AsRef<str>>(&self, msg: S);
        )+
    );
}

/// Template for [Logger] trait method implementations.
macro_rules! gen_level_methods_impl {
    ($($fn:ident),+ $(,)?) => (
        $(
            fn $fn<S: AsRef<str>>(&self, msg: S) {
                level_method!($fn)(self, msg.as_ref())
            }
        )+
    );
}

/* ---------------------------------- */

/**
The application's log buffer: the last [LOG_CAPACITY] messages. Those at
`to_stderr` or more severe are also printed to stderr when added, as long
as the TUI isn't up (during setup, and after the terminal is restored).

The echo level is fixed when the buffer is built; the default for the app
is [LogLevel::Notice], `--verbose` / `--debug` build it with a lower one.
*/
pub fn new_buffer(to_stderr: LogLevel) -> LogBuffer {
    LogBuffer::new(LOG_CAPACITY).echo(Echo::Stderr, to_stderr)
}

/* ---------------------------------- */

/// A simple logger trait for logging messages and retrieving them.
pub trait Logger {
    /// Log a simple string message (at info level) with the logger.
    fn log<S: AsRef<str>>(&self, msg: S);

    /// Retrieve all logged messages as plain strings.
    fn messages(&self) -> Vec<String>;

    /// Retrieve all logged messages as timestamped strings.
    fn timestamped(&self) -> Vec<String>;

    /// The number of logged messages.
    fn len(&self) -> usize;

    // Define level-specific logging methods to be implemented.
    gen_level_methods_trait!(crit, error, warn, notice, info, debug, trace);
}

impl Logger for LogBuffer {
    fn log<S: AsRef<str>>(&self, msg: S) {
        LogBuffer::info(self, msg.as_ref())
    }

    /// (Not `e.to_string()`: that resolves to the timestamped `Display` impl.)
    fn messages(&self) -> Vec<String> {
        self.with(|msgs| msgs.iter().map(|e| e.msg.clone()).collect())
    }

    fn timestamped(&self) -> Vec<String> {
        self.with(|msgs| msgs.iter().map(ToString::to_string).collect())
    }

    fn len(&self) -> usize {
        LogBuffer::len(self)
    }

    // Implement level-specific logging methods.
    gen_level_methods_impl!(crit, error, warn, notice, info, debug, trace);
}

/* -------------------------------------------------------------------------- */

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn messages_have_no_timestamp_or_level() {
        let buf = new_buffer(LogLevel::Critical);
        buf.log("hello");
        Logger::warn(&buf, "careful");
        assert_eq!(buf.messages(), vec!["hello", "careful"]);
        assert_ne!(buf.messages(), buf.timestamped());
        assert!(buf.timestamped()[1].ends_with("WARN: careful"));
        assert_eq!(Logger::len(&buf), 2);
    }

    #[test]
    fn trait_levels_reach_the_buffer() {
        let buf = new_buffer(LogLevel::Critical);
        Logger::crit(&buf, "a");
        Logger::trace(&buf, "b");
        let levels: Vec<LogLevel> = buf.with(|msgs| msgs.iter().map(|e| e.level).collect());
        assert_eq!(levels, [LogLevel::Critical, LogLevel::Trace]);
    }
}
