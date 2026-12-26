//! The server's limit on open files, which its connections count toward.
//!
//! The entry points bound how many connections callers can hold, which protects the server only
//! while the process may open more files than those bounds add up to. Some platforms start a
//! process with a lower limit than that, so the server raises its own.

use std::io;

use tracing::{info, warn};

/// Open files the server needs. The connection limits of its entry points add up to about 650,
/// counting the engine connection behind each served request; the rest is for signed-in callers,
/// nodes, files and child processes.
///
/// Child processes inherit the limit. It stays at the most descriptors `select` can watch, so a
/// program using it is safe without getting the original limit back.
const SERVER_OPEN_FILES: libc::rlim_t = libc::FD_SETSIZE as libc::rlim_t;

/// Raises this process's open-file limit to what the server needs, as far as the system allows,
/// and logs the result. A higher limit stays, and a failure leaves the limit as it was.
pub fn raise_server_limit() {
    match raise_to(SERVER_OPEN_FILES) {
        Ok(limit) if limit >= SERVER_OPEN_FILES => {
            info!(
                event_kind = "open_file_limit",
                limit, "open-file limit covers the server's connections"
            );
        }
        Ok(limit) => warn!(
            event_kind = "open_file_limit",
            limit,
            needed = SERVER_OPEN_FILES,
            "the system's open-file limit is below what the server needs; many connections at \
             once can exhaust it"
        ),
        Err(error) => warn!(
            event_kind = "open_file_limit_unchanged",
            needed = SERVER_OPEN_FILES,
            error = %error,
            "could not raise the open-file limit; many connections at once can exhaust it"
        ),
    }
}

/// Raises the soft limit toward `needed` and returns the one in effect.
fn raise_to(needed: libc::rlim_t) -> io::Result<libc::rlim_t> {
    let current = read()?;
    let Some(raised) = raised(current, needed) else {
        return Ok(current.rlim_cur);
    };

    // SAFETY: `raised` is a valid rlimit for the duration of the call, which only reads it.
    if unsafe { libc::setrlimit(libc::RLIMIT_NOFILE, &raised) } != 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(raised.rlim_cur)
}

fn read() -> io::Result<libc::rlimit> {
    let mut limit = libc::rlimit {
        rlim_cur: 0,
        rlim_max: 0,
    };
    // SAFETY: `limit` is a valid rlimit the call fills in.
    if unsafe { libc::getrlimit(libc::RLIMIT_NOFILE, &mut limit) } != 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(limit)
}

/// The limit to set for `needed` open files, never past the hard limit; none when `current`
/// already allows as many as it can.
fn raised(current: libc::rlimit, needed: libc::rlim_t) -> Option<libc::rlimit> {
    let soft = needed.min(current.rlim_max);
    (soft > current.rlim_cur).then_some(libc::rlimit {
        rlim_cur: soft,
        ..current
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        test_support::child::{assert_success, current_test_command},
        timing::Timing,
    };

    const LOWERED: &str = "DOTCORE_TEST_LOWERED_OPEN_FILES";

    #[test]
    fn the_limit_rises_to_the_need_but_never_past_the_hard_limit_and_never_falls() {
        let soft = |rlim_cur, rlim_max| {
            raised(libc::rlimit { rlim_cur, rlim_max }, 1024)
                .map(|limit| (limit.rlim_cur, limit.rlim_max))
        };

        assert_eq!(
            soft(256, libc::RLIM_INFINITY),
            Some((1024, libc::RLIM_INFINITY))
        );
        assert_eq!(soft(256, 512), Some((512, 512)));
        assert_eq!(soft(512, 512), None);
        assert_eq!(soft(1024, 4096), None);
        assert_eq!(soft(65_536, 65_536), None);
        assert_eq!(soft(libc::RLIM_INFINITY, libc::RLIM_INFINITY), None);
    }

    #[test]
    fn the_server_limit_leaves_room_past_its_own_connection_limits() {
        let timing = Timing::production();
        let inference = timing.inference_entry;
        let connections = inference.unproven_connections
            + inference.waiting_for_slot
            + inference.busy_replies
            // Each served request and share connection also holds one to an engine.
            + 2 * inference.serving_slots
            + 2 * timing.sharing.connections
            + timing.management_entry.idle_connections
            + timing.private.handshakes;

        assert!(
            connections as libc::rlim_t + 256 <= SERVER_OPEN_FILES,
            "{connections} connections leave too few open files for everything else"
        );
    }

    /// The limit belongs to the whole process, so it changes only in a child running this test.
    #[test]
    fn a_process_started_with_a_low_limit_raises_it() {
        if std::env::var_os(LOWERED).is_some() {
            let hard = read().expect("open-file limit").rlim_max;
            let low = libc::rlimit {
                rlim_cur: 256,
                rlim_max: hard,
            };
            // SAFETY: `low` is a valid rlimit for the duration of the call.
            assert_eq!(unsafe { libc::setrlimit(libc::RLIMIT_NOFILE, &low) }, 0);

            raise_server_limit();

            let limit = read().expect("open-file limit");
            assert_eq!((limit.rlim_cur, limit.rlim_max), (1024.min(hard), hard));
            return;
        }

        let output =
            current_test_command("open_files::tests::a_process_started_with_a_low_limit_raises_it")
                .env(LOWERED, "1")
                .output()
                .expect("child test process");
        assert_success(&output, "raising a low open-file limit");
    }
}
