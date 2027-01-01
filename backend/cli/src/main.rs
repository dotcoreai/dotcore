//! Entry point for the `dotc` product CLI process.
//!
//! It prepares the process, parses the command line, and hands the parsed
//! command to the library for dispatch, converting any failure into the
//! process exit code.

use std::{process::ExitCode, time::Duration};

fn main() -> ExitCode {
    // A shell asking for completions reads the answer on stdout, so this runs first.
    dotc::complete_shell_request();
    dotc::initialize_tracing();
    // Libraries that build TLS configurations on their own, such as the gRPC and HTTP clients,
    // read the process default.
    dotcore_site::tls::install_process_default();

    let command = match dotc::Cli::parse_process() {
        Ok(command) => command,
        Err(exit_code) => return exit_code,
    };
    // The join command has captured its token. Don't pass it to probes or the running node.
    // SAFETY: startup is still single-threaded, before the runtime starts its workers.
    unsafe { std::env::remove_var("DOTCORE_JOIN_TOKEN") };

    let verbose = command.verbose;
    let runtime = match dotc::build_runtime() {
        Ok(runtime) => runtime,
        Err(error) => return dotc::report_failure(error, verbose),
    };

    let outcome = runtime.block_on(dotc::dispatch(command));
    // A terminal prompt left blocked on its read cannot be cancelled; do not wait for it.
    runtime.shutdown_timeout(Duration::from_millis(250));
    match outcome {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => dotc::report_failure(error, verbose),
    }
}
